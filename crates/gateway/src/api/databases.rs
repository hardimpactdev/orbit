//! Database routes: database servers, the databases on them (database connections) and their
//! users.
//!
//! Fields, rules and refusal codes follow Orbit's StoreDatabaseServerRequest,
//! StoreDatabaseConnectionRequest, StoreDatabaseUserRequest, CreateServerDatabaseAction,
//! MysqlNames and DatabaseUserPrivileges, for PostgreSQL: the database role runs one PostgreSQL
//! 18 server per node, as Docker container `<prefix>-postgres`. The node keeps the server's
//! admin password; the agent reaches the server as `postgres` over the container's socket.
//! MySQL and Valkey servers, external registration, test databases, import and query are
//! not part of this Gateway yet.

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{
        self,
        databases::{self as ddb, Database, DatabaseTaken, NewDatabase, Server, ServerTaken, User},
    },
    operations::{self, JobResult, is_online},
    secret,
};

/// Operation kinds.
pub mod kind {
    pub const SERVER_CREATE: &str = "database_server.create";
    pub const CREATE: &str = "database.create";
    pub const DESTROY: &str = "database.destroy";
    pub const USER_CREATE: &str = "database_user.create";
}

/// The PostgreSQL image tag the database role runs.
const POSTGRES_TAG: &str = "18";
/// Orbit's generated password length.
const PASSWORD_LENGTH: usize = 40;
/// PostgreSQL's identifier limit and Orbit's login limit.
const DATABASE_MAX_LENGTH: usize = 63;
const USER_MAX_LENGTH: usize = 32;

pub fn routes(route: &mut Router) {
    route.get("/database-servers", server_list);
    route.post("/database-servers", server_create);
    route.get("/database-servers/{server}", server_show);
    route.get("/database-connections", list);
    route.post("/database-connections", create);
    route.get("/database-connections/{database}", show);
    route.delete("/database-connections/{database}", destroy);
    route.post("/database-connections/{database}/users", user_create);
}

// ---- names ----

/// Orbit's slug: lowercase letters and digits, words joined by single hyphens, at most 63.
pub fn valid_slug(slug: &str) -> bool {
    (1..=63).contains(&slug.len())
        && slug.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Orbit's `MysqlNames`: lowercase, anything but letters, digits and `_` becomes `_`, and a
/// name over the limit keeps its start plus `_` and 8 hex digits of its SHA-1.
pub fn limited_name(name: &str, max: usize) -> String {
    let name: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.len() <= max {
        return name;
    }
    let hash = sha1_smol::Sha1::from(name.as_bytes()).digest().to_string();
    let suffix = format!("_{}", &hash[..8]);
    format!("{}{suffix}", &name[..max - suffix.len()])
}

/// Orbit's `DatabaseUserPrivileges::USERNAME_PATTERN`.
pub fn valid_username(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Names PostgreSQL keeps for itself (Orbit's `DatabaseUserPrivileges::reserved`).
pub fn reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "postgres",
        "public",
        "none",
        "current_user",
        "session_user",
        "current_role",
        "system_user",
    ]
    .contains(&name.as_str())
        || name.starts_with("pg_")
}

/// Databases PostgreSQL keeps for itself (Orbit's Rust Gateway `database/create.rs`
/// `system_database`).
pub fn system_database(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "postgres" || name.starts_with("template")
}

fn reserved_error(name: &str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.user_reserved",
        format!("user {name} is the server's admin login or a system role"),
    )
}

// ---- servers ----

fn server_view(conn: &rusqlite::Connection, s: Server) -> rusqlite::Result<Value> {
    let mut v = json!(s);
    v["databases_count"] = json!(ddb::count_databases(conn, s.id)?);
    Ok(v)
}

fn find_server(state: &AppState, slug: &str) -> ApiResult<Server> {
    ddb::get_server(&state.db.lock().unwrap(), slug)?
        .ok_or_else(|| ApiError::not_found(format!("database server {slug} not found")))
}

/// The node exists, holds an active database role and is online.
fn database_node(state: &AppState, node: &str) -> ApiResult<()> {
    let n = db::get_node(&state.db.lock().unwrap(), node)?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    if !n
        .roles
        .iter()
        .any(|r| r.role == "database" && r.status == "active")
    {
        return Err(ApiError::conflict(
            "database.node_role_missing",
            format!("node {node} has no active database role"),
        ));
    }
    if !is_online(n.last_seen, Utc::now()) {
        return Err(ApiError::conflict(
            "database.node_offline",
            format!("node {node} is offline"),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerBody {
    slug: String,
    node: String,
    driver: Option<String>,
    tag: Option<String>,
    port: Option<u16>,
}

fn validate_server(b: &ServerBody) -> ApiResult<()> {
    if !valid_slug(&b.slug) {
        return Err(ApiError::validation(
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if b.driver.as_deref().is_some_and(|d| d != "pgsql") {
        return Err(ApiError::validation(
            "driver must be pgsql: the database role runs PostgreSQL",
        ));
    }
    if b.tag.as_deref().is_some_and(|t| t != POSTGRES_TAG) {
        return Err(ApiError::validation(format!(
            "tag must be {POSTGRES_TAG}: the database role runs postgres:{POSTGRES_TAG}"
        )));
    }
    if b.port == Some(0) {
        return Err(ApiError::validation("port must be between 1 and 65535"));
    }
    Ok(())
}

async fn server_create(
    state: Inject<AppState>,
    body: Result<Json<ServerBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    validate_server(&body)?;
    database_node(&state, &body.node)?;
    let port = i64::from(body.port.unwrap_or(5432));
    let id = ddb::upsert_server(
        &state.db.lock().unwrap(),
        &body.slug,
        "pgsql",
        &body.node,
        POSTGRES_TAG,
        port,
        Utc::now(),
    )?
    .map_err(|taken| match taken {
        ServerTaken::Slug => ApiError::conflict(
            "database.server_slug_conflict",
            format!("database server {} already exists", body.slug),
        ),
        ServerTaken::Node => ApiError::conflict(
            "database.server_slug_conflict",
            format!("node {} already has a database server", body.node),
        ),
    })?;
    let input = json!({"slug": body.slug, "node": body.node, "driver": "pgsql", "tag": POSTGRES_TAG, "port": body.port});
    let params = json!({"driver": "pgsql", "tag": POSTGRES_TAG, "port": body.port});
    let op = operations::start(&state, &body.node, kind::SERVER_CREATE, input, {
        let node = body.node.clone();
        move |s| server_create_job(s, node, id, params)
    })?;
    Ok(accepted(op))
}

async fn server_create_job(state: AppState, node: String, id: i64, params: Value) -> JobResult {
    let res = operations::send_action(&state, &node, action::DATABASE_SERVER_CREATE, params).await;
    let conn = state.db.lock().unwrap();
    let now = Utc::now();
    match &res {
        Ok(out) => ddb::set_server_status(&conn, id, "active", out["port"].as_i64(), now),
        Err(_) => ddb::set_server_status(&conn, id, "failed", None, now),
    }
    .map_err(db_err)?;
    res
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn server_list(
    state: Inject<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let conn = state.db.lock().unwrap();
    let mut servers = ddb::list_servers(&conn, after.as_deref(), limit + 1)?;
    let next = if servers.len() > limit {
        servers.truncate(limit);
        servers.last().map(|s| encode_cursor(&s.slug))
    } else {
        None
    };
    let items = servers
        .into_iter()
        .map(|s| server_view(&conn, s))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(page(items, next))
}

async fn server_show(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult {
    let server = find_server(&state, &slug)?;
    let conn = state.db.lock().unwrap();
    let databases = ddb::list_databases(&conn, Some(server.id), None, 10_000)?;
    let mut v = server_view(&conn, server)?;
    v["databases"] = json!(databases);
    Ok(data(v))
}

// ---- databases ----

fn view(conn: &rusqlite::Connection, d: Database) -> rusqlite::Result<Value> {
    let server = ddb::get_server_by_id(conn, d.server_id)?;
    let users = ddb::list_users(conn, d.id)?;
    let mut v = json!(d);
    v["server"] = json!(server.as_ref().map(|s| &s.slug));
    v["node"] = json!(server.as_ref().map(|s| &s.node));
    v["port"] = json!(server.as_ref().map(|s| s.port));
    v["has_password"] = json!(!d.password.is_empty());
    v["users"] = json!(users);
    v["users_count"] = json!(users.len());
    Ok(v)
}

fn find(state: &AppState, slug: &str) -> ApiResult<Database> {
    ddb::get_database(&state.db.lock().unwrap(), slug)?
        .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    slug: String,
    server: String,
    instance_id: Option<i64>,
    test_processes: Option<i64>,
    locale: Option<String>,
}

async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if !valid_slug(&body.slug) {
        return Err(ApiError::validation(
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if body
        .locale
        .as_deref()
        .is_some_and(|l| !["C", "C.UTF-8"].contains(&l))
    {
        return Err(ApiError::validation("locale must be C or C.UTF-8"));
    }
    if body.test_processes.is_some() && body.instance_id.is_none() {
        return Err(ApiError::validation("test_processes requires instance_id"));
    }
    if let Some(id) = body.instance_id {
        // An Instance's database and its test pool come with the instance family.
        return Err(ApiError::not_found(format!("instance {id} not found")));
    }
    let server = ddb::get_server(&state.db.lock().unwrap(), &body.server)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "database.server_missing",
            format!("database server {} not found", body.server),
        )
    })?;
    if server.status != "active" {
        return Err(ApiError::conflict(
            "database.server_inactive",
            format!("database server {} is {}", server.slug, server.status),
        ));
    }
    database_node(&state, &server.node)?;
    let database = limited_name(&body.slug, DATABASE_MAX_LENGTH);
    let username = limited_name(&body.slug, USER_MAX_LENGTH);
    if system_database(&database) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.system_database",
            format!("{database} is a system database"),
        ));
    }
    if reserved(&username) {
        return Err(reserved_error(&username));
    }
    let password = secret::random(PASSWORD_LENGTH).map_err(|err| {
        tracing::error!(%err, "generate database password");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not generate a password",
        )
    })?;
    let id = ddb::insert_database(
        &state.db.lock().unwrap(),
        &NewDatabase {
            slug: &body.slug,
            driver: "pgsql",
            server_id: server.id,
            database: &database,
            locale: body.locale.as_deref(),
            username: &username,
            password: &password,
        },
        Utc::now(),
    )?
    .map_err(|taken| match taken {
        DatabaseTaken::Slug => ApiError::conflict(
            "database.slug_conflict",
            format!("database {} already exists", body.slug),
        ),
        DatabaseTaken::Name => ApiError::conflict(
            "database.name_conflict",
            format!(
                "server {} already has a database or login named {database}",
                server.slug
            ),
        ),
    })?;
    let input = json!({"slug": body.slug, "server": server.slug, "database": database, "username": username, "locale": body.locale});
    let params = json!({"database": database, "username": username, "password": password, "locale": body.locale});
    let op = operations::start(&state, &server.node, kind::CREATE, input, {
        let node = server.node.clone();
        move |s| create_job(s, node, id, params)
    })?;
    Ok(accepted(op))
}

async fn create_job(state: AppState, node: String, id: i64, params: Value) -> JobResult {
    let res = operations::send_action(&state, &node, action::DATABASE_CREATE, params).await;
    let status = if res.is_ok() { "active" } else { "failed" };
    ddb::set_database_status(&state.db.lock().unwrap(), id, status, Utc::now()).map_err(db_err)?;
    res
}

#[derive(Deserialize)]
struct DatabaseListQuery {
    server: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(
    state: Inject<AppState>,
    query: Result<Query<DatabaseListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let server_id = match &q.server {
        Some(slug) => Some(find_server(&state, slug)?.id),
        None => None,
    };
    let conn = state.db.lock().unwrap();
    let mut items = ddb::list_databases(&conn, server_id, after.as_deref(), limit + 1)?;
    let next = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|d| encode_cursor(&d.slug))
    } else {
        None
    };
    let items = items
        .into_iter()
        .map(|d| view(&conn, d))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(page(items, next))
}

async fn show(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult {
    let d = find(&state, &slug)?;
    Ok(data(view(&state.db.lock().unwrap(), d)?))
}

/// The server and node of a database that is not changing.
fn settled(state: &AppState, d: &Database) -> ApiResult<Server> {
    if matches!(d.status.as_str(), "pending" | "removing") {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is {}", d.slug, d.status),
        ));
    }
    let server = ddb::get_server_by_id(&state.db.lock().unwrap(), d.server_id)?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    database_node(state, &server.node)?;
    Ok(server)
}

async fn destroy(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let d = find(&state, &slug)?;
    let attached = ddb::instance_attachments(&state.db.lock().unwrap(), d.id)?;
    if attached > 0 || d.owner_instance_id.is_some() {
        return Err(ApiError::conflict(
            "database.connection_attached",
            format!("database {slug} is attached to an Instance; detach it first"),
        ));
    }
    let server = settled(&state, &d)?;
    let users = ddb::list_users(&state.db.lock().unwrap(), d.id)?;
    let mut logins: Vec<String> = users.into_iter().map(|u| u.username).collect();
    logins.push(d.username.clone());
    let previous = d.status.clone();
    ddb::set_database_status(&state.db.lock().unwrap(), d.id, "removing", Utc::now())?;
    let input =
        json!({"slug": d.slug, "server": server.slug, "database": d.database, "users": logins});
    let params = json!({"database": d.database, "users": logins});
    let op = operations::start(&state, &server.node, kind::DESTROY, input, {
        let node = server.node.clone();
        move |s| destroy_job(s, node, d.id, previous, params)
    })?;
    Ok(accepted(op))
}

async fn destroy_job(
    state: AppState,
    node: String,
    id: i64,
    previous: String,
    params: Value,
) -> JobResult {
    let res = operations::send_action(&state, &node, action::DATABASE_DESTROY, params).await;
    let conn = state.db.lock().unwrap();
    match &res {
        Ok(_) => ddb::delete_database(&conn, id),
        Err(_) => ddb::set_database_status(&conn, id, &previous, Utc::now()),
    }
    .map_err(db_err)?;
    res
}

// ---- users ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserBody {
    username: String,
    password: String,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    replication: bool,
}

fn validate_user(b: &UserBody) -> ApiResult<()> {
    if !valid_username(&b.username) {
        return Err(ApiError::validation(
            "username must be 1 to 32 letters, digits or _, not starting with a digit",
        ));
    }
    if b.password.is_empty() || b.password.len() > 1024 || b.password.contains(['\0', '\r', '\n']) {
        return Err(ApiError::validation(
            "password must be 1 to 1024 characters without NUL or line breaks",
        ));
    }
    if reserved(&b.username) {
        return Err(reserved_error(&b.username));
    }
    Ok(())
}

async fn user_create(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<UserBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    validate_user(&body)?;
    let d = find(&state, &slug)?;
    if d.status != "active" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is {}", d.status),
        ));
    }
    let server = settled(&state, &d)?;
    if ddb::username_elsewhere(&state.db.lock().unwrap(), server.id, d.id, &body.username)? {
        return Err(ApiError::conflict(
            "database.name_conflict",
            format!(
                "login {} belongs to another database or is this database's owner",
                body.username
            ),
        ));
    }
    let known = ddb::list_users(&state.db.lock().unwrap(), d.id)?
        .iter()
        .any(|u| u.username == body.username);
    let input = json!({"database": slug, "username": body.username, "read_only": body.read_only, "replication": body.replication});
    let params = json!({
        "database": d.database, "owner": d.username, "username": body.username,
        "password": body.password, "read_only": body.read_only, "replication": body.replication,
        "known_user": known,
    });
    let user = User {
        username: body.username,
        password: body.password,
        read_only: body.read_only,
        replication: body.replication,
        created_at: Utc::now(),
    };
    let op = operations::start(&state, &server.node, kind::USER_CREATE, input, {
        let node = server.node.clone();
        move |s| user_create_job(s, node, d.id, user, params)
    })?;
    Ok(accepted(op))
}

async fn user_create_job(
    state: AppState,
    node: String,
    id: i64,
    user: User,
    params: Value,
) -> JobResult {
    let out = operations::send_action(&state, &node, action::DATABASE_USER_CREATE, params).await?;
    ddb::upsert_user(&state.db.lock().unwrap(), id, &user).map_err(db_err)?;
    Ok(out)
}

fn db_err(err: rusqlite::Error) -> String {
    tracing::error!(%err, "database error in database operation");
    "database error".into()
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::tests::{TestState, call, state};

    #[test]
    fn names_follow_orbit() {
        assert!(valid_slug("app-dev-2"));
        for bad in ["", "App", "a--b", "-a", "a_b", &"a".repeat(64)] {
            assert!(!valid_slug(bad), "{bad:?}");
        }
        assert_eq!(limited_name("app-dev", 32), "app_dev");
        let long = "a-very-long-database-slug-that-goes-on-and-on";
        let user = limited_name(long, 32);
        assert_eq!(user.len(), 32);
        assert_eq!(user, "a_very_long_database_sl_771dfeb8");
        assert_eq!(user, limited_name(long, 32));
        assert_eq!(limited_name(long, 63), long.replace('-', "_"));
        assert!(valid_username("_reader1"));
        for bad in ["", "1abc", "a-b", &"a".repeat(33)] {
            assert!(!valid_username(bad), "{bad:?}");
        }
        assert!(reserved("Postgres") && reserved("pg_monitor") && !reserved("app"));
        assert!(system_database("template1") && system_database("postgres"));
        assert!(!system_database("shop"));
    }

    fn database_node_record(s: &TestState, online: bool) {
        let conn = s.db.lock().unwrap();
        db::insert_node(&conn, "db", "h", &["database".into()], Utc::now()).unwrap();
        db::set_role(&conn, "db", "database", "active", Utc::now()).unwrap();
        if online {
            db::record_heartbeat(&conn, "db", "0.1.0", Utc::now()).unwrap();
        }
    }

    #[tokio::test]
    async fn server_create_validates_and_needs_a_database_node() {
        let s = state().await;
        for body in [
            json!({"slug": "Pg", "node": "db"}),
            json!({"slug": "pg", "node": "db", "driver": "mysql"}),
            json!({"slug": "pg", "node": "db", "tag": "17"}),
            json!({"slug": "pg", "node": "db", "port": 0}),
            json!({"slug": "pg", "node": "db", "root_password": "x"}),
        ] {
            let (status, _) = call(
                &s,
                Method::POST,
                "/api/v1/database-servers",
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let body = json!({"slug": "pg", "node": "db"});
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        database_node_record(&s, false);
        let (_, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(body.clone()),
        )
        .await;
        assert_eq!(res["error"]["code"], "database.node_offline");
        db::record_heartbeat(&s.db.lock().unwrap(), "db", "0.1.0", Utc::now()).unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database_server.create");
        let (status, res) = call(&s, Method::POST, "/api/v1/database-servers", Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.server_slug_conflict");
        let (_, res) = call(&s, Method::GET, "/api/v1/database-servers/pg", None).await;
        assert_eq!(res["data"]["status"], "pending");
        assert_eq!(res["data"]["databases"], json!([]));
        assert_eq!(res["data"]["databases_count"], 0);
    }

    /// An active server `pg` on online node `db`.
    fn active_server(s: &TestState) -> i64 {
        database_node_record(s, true);
        let conn = s.db.lock().unwrap();
        let id = ddb::upsert_server(&conn, "pg", "pgsql", "db", "18", 5432, Utc::now())
            .unwrap()
            .unwrap();
        ddb::set_server_status(&conn, id, "active", None, Utc::now()).unwrap();
        id
    }

    #[tokio::test]
    async fn create_derives_names_and_hides_the_password() {
        let s = state().await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-dev", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(res["error"]["code"], "database.server_missing");
        active_server(&s);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "template0", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.system_database");
        for body in [
            json!({"slug": "shop-dev", "server": "pg", "locale": "de_DE"}),
            json!({"slug": "shop-dev", "server": "pg", "test_processes": 2}),
            json!({"slug": "shop-dev", "server": "pg", "host": "x"}),
        ] {
            let (status, _) = call(
                &s,
                Method::POST,
                "/api/v1/database-connections",
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-dev", "server": "pg", "instance_id": 4})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-dev", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["database"], "shop_dev");
        assert_eq!(res["data"]["input"]["username"], "shop_dev");
        assert!(res["data"]["input"].get("password").is_none());
        let (_, res) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop-dev",
            None,
        )
        .await;
        let d = &res["data"];
        assert_eq!(d["server"], "pg");
        assert_eq!(d["has_password"], true);
        assert_eq!(d["users_count"], 0);
        assert!(d.get("password").is_none());
        let password = ddb::get_database(&s.db.lock().unwrap(), "shop-dev")
            .unwrap()
            .unwrap()
            .password;
        assert_eq!(password.len(), 40);
        assert!(!res.to_string().contains(&password));

        // Pending: no destroy and no users yet.
        let (status, res) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-dev",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "operation.target_busy");
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-dev/users",
            Some(json!({"username": "reader", "password": "pw"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn users_are_validated_and_never_the_owner_or_a_system_role() {
        let s = state().await;
        let server = active_server(&s);
        let id = ddb::insert_database(
            &s.db.lock().unwrap(),
            &NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: server,
                database: "shop",
                locale: None,
                username: "shop",
                password: "p",
            },
            Utc::now(),
        )
        .unwrap()
        .unwrap();
        ddb::set_database_status(&s.db.lock().unwrap(), id, "active", Utc::now()).unwrap();
        let uri = "/api/v1/database-connections/shop/users";
        for (body, code) in [
            (
                json!({"username": "1a", "password": "p"}),
                "validation_failed",
            ),
            (
                json!({"username": "a", "password": "p\nq"}),
                "validation_failed",
            ),
            (
                json!({"username": "a", "password": ""}),
                "validation_failed",
            ),
            (
                json!({"username": "a", "password": "p", "read_only": "yes"}),
                "validation_failed",
            ),
            (
                json!({"username": "pg_read", "password": "p"}),
                "database.user_reserved",
            ),
        ] {
            let (status, res) = call(&s, Method::POST, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(res["error"]["code"], code, "{body}");
        }
        let (status, res) = call(
            &s,
            Method::POST,
            uri,
            Some(json!({"username": "shop", "password": "p"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.name_conflict");
        let (status, res) = call(
            &s,
            Method::POST,
            uri,
            Some(json!({"username": "reader", "password": "secret-pw", "read_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(res["data"]["kind"], "database_user.create");
        assert!(!res.to_string().contains("secret-pw"));
    }
}
