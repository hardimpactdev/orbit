//! Database routes: database servers, the databases on them (database connections) and their
//! users.
//!
//! Fields, rules and refusal codes follow Orbit's StoreDatabaseServerRequest,
//! StoreDatabaseConnectionRequest, StoreDatabaseUserRequest, CreateServerDatabaseAction,
//! MysqlNames and DatabaseUserPrivileges, for PostgreSQL: a node with the database role runs one
//! PostgreSQL 18 server, as Docker container `<prefix>-postgres`, made by `database:server:create`.
//! As in Orbit, the Gateway generates the server's admin password and keeps it encrypted; the
//! server publishes on the node's private address (its `host`) and on the Instance bridge. The
//! agent reaches it over that private address through sqlx with the admin password (only
//! `database_server.create` resets the admin password over the container's peer-auth socket).
//! MySQL and Valkey servers, external registration and test databases are not part of this
//! Gateway yet. Reads, writes and imports live in `sql` and `import`.

pub(crate) mod import;
mod sql;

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

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit,
    private_address,
};
use crate::{
    AppState,
    db::Operation,
    db::{
        self,
        databases::{
            self as ddb, Database, DatabaseTaken, NewDatabase, Server, ServerRemovalRefused,
            ServerTaken, User,
        },
    },
    operations::{self, Job, JobResult},
    secret,
};

/// Operation kinds.
pub mod kind {
    pub const SERVER_CREATE: &str = "database_server.create";
    pub const CREATE: &str = "database.create";
    pub const DESTROY: &str = "database.destroy";
    pub const USER_CREATE: &str = "database_user.create";
    pub const UPDATE: &str = "database.update";
    pub const SERVER_DESTROY: &str = "database_server.destroy";
    pub const READ: &str = "database.read";
    pub const WRITE: &str = "database.write";
    pub const IMPORT: &str = "database.import";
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
    route.patch("/database-servers/{server}", server_update);
    route.delete("/database-servers/{server}", server_destroy);
    route.get("/database-connections", list);
    route.post("/database-connections", create);
    route.get("/database-connections/{database}", show);
    route.patch("/database-connections/{database}", update);
    route.delete("/database-connections/{database}", destroy);
    route.get("/database-connections/{database}/users", user_list);
    route.post("/database-connections/{database}/users", user_create);
    route.get("/database-connections/{database}/tables", sql::tables);
    route.post("/database-connections/{database}/query", sql::query);
    route
        .post("/database-connections/{database}/import", import::import)
        .middleware(import::LimitBody::none())
        .middleware(import::upload_timeout());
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

async fn server_view(s: Server) -> crate::db::Result<Value> {
    let mut v = json!(s);
    v["databases_count"] = json!(ddb::count_databases(s.id).await?);
    Ok(v)
}

async fn find_server(slug: &str) -> ApiResult<Server> {
    ddb::get_server(slug)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database server {slug} not found")))
}

/// The node exists, holds an active database role and is online.
async fn database_node(state: &AppState, node: &str) -> ApiResult<db::Node> {
    let n = db::get_node(node)
        .await?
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
    super::require_online_at_request(state, &n, || {
        ApiError::conflict("database.node_offline", format!("node {node} is offline"))
    })?;
    Ok(n)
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
            "slug",
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if b.driver.as_deref().is_some_and(|d| d != "pgsql") {
        return Err(ApiError::validation(
            "driver",
            "driver must be pgsql: the database role runs PostgreSQL",
        ));
    }
    if b.tag.as_deref().is_some_and(|t| t != POSTGRES_TAG) {
        return Err(ApiError::validation(
            "tag",
            format!("tag must be {POSTGRES_TAG}: the database role runs postgres:{POSTGRES_TAG}"),
        ));
    }
    if b.port == Some(0) {
        return Err(ApiError::validation(
            "port",
            "port must be between 1 and 65535",
        ));
    }
    Ok(())
}

async fn server_create(
    state: Inject<AppState>,
    body: Result<Json<ServerBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    validate_server(&body)?;
    let address = private_address(&database_node(&state, &body.node).await?)?;
    let port = i64::from(body.port.unwrap_or(5432));
    let id = ddb::upsert_server(
        &body.slug,
        "pgsql",
        &body.node,
        POSTGRES_TAG,
        port,
        Utc::now(),
    )
    .await?
    .map_err(|taken| match taken {
        ServerTaken::Slug => ApiError::conflict(
            "database.server_slug_conflict",
            format!("database server {} already exists", body.slug),
        ),
        ServerTaken::Node => ApiError::conflict(
            "database.server_slug_conflict",
            format!("node {} already has a database server", body.node),
        ),
        ServerTaken::Port(process) => ApiError::conflict(
            "database.server_port_in_use",
            format!(
                "Process [{process}] on Node [{}] already publishes port {port}.",
                body.node
            ),
        ),
    })?;
    // A retry keeps the password the first start made the data with.
    ddb::root_password(id, &admin_password()?).await?;
    let input = json!({"slug": body.slug, "node": body.node, "driver": "pgsql", "tag": POSTGRES_TAG,
        "port": port, "address": address.to_string()});
    let op = operations::start(&state, &body.node, kind::SERVER_CREATE, input, {
        let (node, address) = (body.node.clone(), address.to_string());
        move |s| server_create_job(s, node, body.slug, address)
    })
    .await?;
    Ok(accepted(op))
}

/// Orbit's admin password: 24 random bytes as 48 lowercase hex characters.
const ADMIN_PASSWORD_BYTES: usize = 24;

fn admin_password() -> ApiResult<String> {
    secret::random_hex(ADMIN_PASSWORD_BYTES).map_err(|err| {
        tracing::error!(%err, "generate database server admin password");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not generate a password",
        )
    })
}

fn generated_password() -> ApiResult<String> {
    secret::random(PASSWORD_LENGTH).map_err(|err| {
        tracing::error!(%err, "generate database password");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not generate a password",
        )
    })
}

/// The Operations of this family that can run again after a Gateway restart, from their input and the records: each
/// job reads its params, the passwords included, from the database when it starts. As in Orbit, `database.read`,
/// `database.write` and `database.import` do not: the SQL is never stored, and a read or import is the caller's to run
/// again.
pub(crate) fn resume(state: &AppState, op: &Operation) -> Option<Job> {
    let (s, node) = (state.clone(), op.node.clone());
    let text = |key: &str| op.input[key].as_str().map(str::to_owned);
    Some(match op.kind.as_str() {
        kind::SERVER_CREATE => {
            Box::pin(server_create_job(s, node, text("slug")?, text("address")?))
        }
        kind::SERVER_DESTROY => Box::pin(server_destroy_job(
            s,
            node,
            text("slug")?,
            text("previous")?,
        )),
        kind::CREATE => Box::pin(create_job(s, node, text("slug")?)),
        kind::DESTROY => Box::pin(destroy_job(s, node, text("slug")?, text("previous")?)),
        kind::USER_CREATE => Box::pin(user_create_job(
            s,
            op.id,
            node,
            text("database")?,
            NewUser {
                username: text("username")?,
                read_only: op.input["read_only"].as_bool()?,
                replication: op.input["replication"].as_bool()?,
            },
        )),
        _ => return None,
    })
}

/// The admin password comes from the server's encrypted column.
async fn server_create_job(
    state: AppState,
    node: String,
    slug: String,
    address: String,
) -> JobResult {
    let server = ddb::get_server(&slug)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {slug} was removed"))?;
    let password = ddb::admin_password(server.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {slug} has no admin password"))?;
    let params = json!({"driver": server.driver, "slug": server.slug, "tag": server.tag, "port": server.port,
        "address": address, "password": password.as_str()});
    let res = operations::send_action(&state, &node, action::DATABASE_SERVER_CREATE, params).await;
    let now = Utc::now();
    match &res {
        Ok(out) => {
            let address = out["addresses"][0].as_str().unwrap_or_default();
            ddb::set_server_active(server.id, address, out["bridge_address"].as_str(), now).await
        }
        Err(_) => ddb::set_server_status(server.id, "failed", None, now).await,
    }
    .map_err(db_err)?;
    res
}

/// A database of this family, for its job.
async fn load(slug: &str) -> Result<Database, String> {
    ddb::get_database(slug)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database {slug} was removed"))
}

/// The private address and encrypted admin password of a database's server, for the agent's sqlx session.
async fn server_admin(server_id: i64) -> Result<(String, crate::db::Encrypted<String>), String> {
    let server = ddb::get_server_by_id(server_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {server_id} was removed"))?;
    let address = server
        .address
        .ok_or_else(|| format!("database server {} has no address yet", server.slug))?;
    let root_password = ddb::admin_password(server.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} has no admin password", server.slug))?;
    Ok((address, root_password))
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn server_list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut servers = ddb::list_servers(after.as_deref(), limit + 1).await?;
    let next = if servers.len() > limit {
        servers.truncate(limit);
        servers.last().map(|s| encode_cursor(&s.slug))
    } else {
        None
    };
    let mut views = Vec::with_capacity(servers.len());
    for s in servers {
        views.push(server_view(s).await?);
    }
    let items = views;
    Ok(page(items, next))
}

/// Orbit's `database:server:update`: `{"require_password": true}` closes an adopted Valkey server's passwordless
/// default user (`CloseDatabaseServerAction`). The database role runs PostgreSQL only, whose logins always need a
/// password, so every server answers `database.driver_unsupported`, as Orbit answers for a non-Valkey server.
async fn server_update(
    Path(slug): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let fields = body
        .as_object()
        .ok_or_else(|| ApiError::validation("body", "the body must be a JSON object"))?;
    if let Some(key) = fields.keys().find(|k| *k != "require_password") {
        return Err(ApiError::validation("body", format!("unknown field {key}")));
    }
    // Orbit's `server_close` rules, answered as a field error.
    let refused = match fields.get("require_password") {
        None | Some(Value::Null) => Some("The require password field is required."),
        Some(Value::Bool(true)) => None,
        Some(_) => Some("The require_password field must be true."),
    };
    if let Some(message) = refused {
        return Err(ApiError::validation("require_password", message));
    }
    let server = find_server(&slug).await?;
    Err(ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "database.driver_unsupported",
        format!(
            "Only a redis server can close its default user; {} is {}.",
            server.slug, server.driver
        ),
    ))
}

/// Orbit's `database:server:destroy`: removes an unused server's container; its data volume stays on the node.
async fn server_destroy(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let server = find_server(&slug).await?;
    database_node(&state, &server.node).await?;
    let previous = ddb::begin_server_removal(server.id, Utc::now())
        .await?
        .map_err(|refused| match refused {
            ServerRemovalRefused::InUse => ApiError::conflict(
                "database.server_in_use",
                format!(
                    "database server {slug} still holds databases; destroy their connections first"
                ),
            ),
            ServerRemovalRefused::Busy(status) => ApiError::conflict(
                "database.server_busy",
                format!("database server {slug} is {status}"),
            ),
        })?;
    let input = json!({"slug": server.slug, "node": server.node, "driver": server.driver,
        "previous": previous});
    let op = operations::start(&state, &server.node, kind::SERVER_DESTROY, input, {
        let node = server.node.clone();
        move |s| server_destroy_job(s, node, server.slug, previous)
    })
    .await?;
    Ok(accepted(op))
}

/// On failure the server gets back the status it had before.
async fn server_destroy_job(
    state: AppState,
    node: String,
    slug: String,
    previous: String,
) -> JobResult {
    let server = ddb::get_server(&slug)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {slug} was removed"))?;
    let params = json!({"driver": server.driver, "slug": server.slug});
    let res = operations::send_action(&state, &node, action::DATABASE_SERVER_DESTROY, params).await;
    match &res {
        Ok(_) => ddb::delete_server(server.id).await,
        Err(_) => ddb::set_server_status(server.id, &previous, None, Utc::now()).await,
    }
    .map_err(db_err)?;
    res
}

async fn server_show(Path(slug): Path<String>) -> ApiResult {
    let server = find_server(&slug).await?;
    let databases = ddb::list_databases(Some(server.id), None, 10_000).await?;
    let mut v = server_view(server).await?;
    v["databases"] = json!(databases);
    Ok(data(v))
}

// ---- databases ----

async fn view(d: Database) -> crate::db::Result<Value> {
    let server = ddb::get_server_by_id(d.server_id).await?;
    let users = ddb::list_users(d.id).await?;
    let mut v = json!(d);
    v["server"] = json!(server.as_ref().map(|s| &s.slug));
    v["node"] = json!(server.as_ref().map(|s| &s.node));
    v["port"] = json!(server.as_ref().map(|s| s.port));
    v["has_password"] = json!(!d.password.is_empty());
    v["users"] = json!(users);
    v["users_count"] = json!(users.len());
    Ok(v)
}

async fn find(slug: &str) -> ApiResult<Database> {
    ddb::get_database(slug)
        .await?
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
            "slug",
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if body
        .locale
        .as_deref()
        .is_some_and(|l| !["C", "C.UTF-8"].contains(&l))
    {
        return Err(ApiError::validation(
            "locale",
            "locale must be C or C.UTF-8",
        ));
    }
    if body.test_processes.is_some() && body.instance_id.is_none() {
        return Err(ApiError::validation(
            "test_processes",
            "test_processes requires instance_id",
        ));
    }
    if let Some(id) = body.instance_id {
        // An Instance's database and its test pool come with the instance family.
        return Err(ApiError::not_found(format!("instance {id} not found")));
    }
    let server = ddb::get_server(&body.server).await?.ok_or_else(|| {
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
    database_node(&state, &server.node).await?;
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
    let password = generated_password()?;
    ddb::insert_database(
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
    )
    .await?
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
    let op = operations::start(&state, &server.node, kind::CREATE, input, {
        let node = server.node.clone();
        move |s| create_job(s, node, body.slug)
    })
    .await?;
    Ok(accepted(op))
}

/// The owner's password comes from the database's encrypted column and the server's admin password from the server's.
/// The create tags the owner login it makes with the record's create attempt; a login or database of the name that this
/// attempt did not make is `database.name_conflict`.
async fn create_job(state: AppState, node: String, slug: String) -> JobResult {
    let d = load(&slug).await?;
    let (address, root_password) = server_admin(d.server_id).await?;
    let attempt = d
        .create_attempt
        .as_deref()
        .ok_or("the database has no create attempt")?;
    let params = json!({"address": address, "root_password": root_password.as_str(),
        "database": d.database, "username": d.username,
        "password": d.password.as_str(), "locale": d.locale, "attempt": attempt});
    let res = operations::send_action(&state, &node, action::DATABASE_CREATE, params).await;
    let status = if res.is_ok() { "active" } else { "failed" };
    ddb::set_database_status(d.id, status, Utc::now())
        .await
        .map_err(db_err)?;
    res
}

#[derive(Deserialize)]
struct DatabaseListQuery {
    server: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(query: Result<Query<DatabaseListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let server_id = match &q.server {
        Some(slug) => Some(find_server(slug).await?.id),
        None => None,
    };
    let mut items = ddb::list_databases(server_id, after.as_deref(), limit + 1).await?;
    let next = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|d| encode_cursor(&d.slug))
    } else {
        None
    };
    let mut views = Vec::with_capacity(items.len());
    for d in items {
        views.push(view(d).await?);
    }
    let items = views;
    Ok(page(items, next))
}

async fn show(Path(slug): Path<String>) -> ApiResult {
    let d = find(&slug).await?;
    Ok(data(view(d).await?))
}

/// The fields `database:update` takes (Orbit's `DatabaseConnectionFieldRules::updateKeys`, for what an Omega
/// connection holds: `node` names the server's node).
const UPDATE_FIELDS: [&str; 6] = ["driver", "node", "port", "database", "username", "password"];

/// Orbit's `database:update` on a managed connection (`UpdateDatabaseConnectionAction` with
/// `ManagedSqlConnectionUpdateHook`). Every Omega database lives on a managed PostgreSQL server, so its identity and
/// credentials cannot change: a field that differs answers `database.server_connection_managed`. Fields that match
/// what is stored record a succeeded `database.update` without a run, as Orbit does.
async fn update(
    Path(slug): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let fields = body
        .as_object()
        .ok_or_else(|| ApiError::validation("body", "the body must be a JSON object"))?;
    if let Some(key) = fields.keys().find(|k| !UPDATE_FIELDS.contains(&k.as_str())) {
        return Err(ApiError::validation("body", format!("unknown field {key}")));
    }
    if fields.is_empty() {
        return Err(ApiError::validation(
            "body",
            "Provide at least one database connection field.",
        ));
    }
    for (key, value) in fields {
        let valid = match key.as_str() {
            "port" => value.is_null() || value.as_u64().is_some_and(|p| (1..=65535).contains(&p)),
            "driver" => value
                .as_str()
                .is_some_and(|d| ["mysql", "pgsql", "sqlite", "redis"].contains(&d)),
            _ => value.is_null() || value.is_string(),
        };
        if !valid {
            return Err(ApiError::validation(key, format!("{key} is invalid")));
        }
    }
    let d = find(&slug).await?;
    if matches!(d.status.as_str(), "pending" | "removing") || import::busy(&d) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is changing", d.slug),
        ));
    }
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    let current = |key: &str| match key {
        "driver" => json!(d.driver),
        "node" => json!(server.node),
        "port" => json!(server.port),
        "database" => json!(d.database),
        "username" => json!(d.username),
        _ => json!(d.password.as_str()),
    };
    if fields.iter().any(|(key, value)| *value != current(key)) {
        return Err(ApiError::conflict(
            "database.server_connection_managed",
            "Create a new managed connection and move its consumers instead of changing its identity or credentials.",
        ));
    }
    let fields: Vec<&String> = fields.keys().collect();
    let op = crate::db::Operation {
        id: uuid::Uuid::new_v4(),
        node: server.node,
        kind: kind::UPDATE.into(),
        input: json!({"slug": d.slug, "fields": fields}),
        status: crate::db::Status::Succeeded,
        result: Some(json!({"backend": "active"})),
        error: None,
        created_at: Utc::now(),
        finished_at: Some(Utc::now()),
    };
    crate::db::insert_operation(&op).await?;
    Ok(accepted(op))
}

/// Orbit's `database:user:list` (`ListDatabaseUsersAction`): the users Orbit created, by username.
async fn user_list(Path(slug): Path<String>) -> ApiResult {
    let d = find(&slug).await?;
    let users: Vec<Value> = ddb::list_users(d.id)
        .await?
        .into_iter()
        .map(|u| {
            let privileges = if u.read_only {
                "read_only"
            } else {
                "read_write"
            };
            let mut v = json!(u);
            v["database_connection"] = json!(d.slug);
            v["privileges"] = json!(privileges);
            v
        })
        .collect();
    Ok(data(users))
}

/// The server and node of a database that is not changing.
async fn settled(state: &AppState, d: &Database) -> ApiResult<Server> {
    if matches!(d.status.as_str(), "pending" | "removing") || import::busy(d) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is {}", d.slug, d.status),
        ));
    }
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    database_node(state, &server.node).await?;
    Ok(server)
}

async fn destroy(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let d = find(&slug).await?;
    let attached = ddb::instance_attachments(d.id).await?;
    if attached > 0 || d.owner_instance_id.is_some() {
        return Err(ApiError::conflict(
            "database.connection_attached",
            format!("database {slug} is attached to an Instance; detach it first"),
        ));
    }
    let server = settled(&state, &d).await?;
    let logins = logins(&d).await?;
    ddb::set_database_status(d.id, "removing", Utc::now()).await?;
    let input = json!({"slug": d.slug, "server": server.slug, "database": d.database,
        "users": logins, "previous": d.status});
    let op = operations::start(&state, &server.node, kind::DESTROY, input, {
        let node = server.node.clone();
        move |s| destroy_job(s, node, d.slug, d.status)
    })
    .await?;
    Ok(accepted(op))
}

/// Every login of a database: its users and its owner.
async fn logins(d: &Database) -> crate::db::Result<Vec<String>> {
    let mut logins: Vec<String> = ddb::list_users(d.id)
        .await?
        .into_iter()
        .map(|u| u.username)
        .collect();
    logins.push(d.username.clone());
    Ok(logins)
}

/// On failure the database gets back the status it had before. The node drops only what it proves Orbit made: the owner
/// carrying the record's create tag, the database that owner holds, and the recorded users. A database whose create
/// succeeded is strict: any other holder of its names refuses the removal (`database.ownership_unproven`). One whose
/// create failed (a name another holder had, say) keeps those names on the server, and its record goes.
async fn destroy_job(state: AppState, node: String, slug: String, previous: String) -> JobResult {
    let d = load(&slug).await?;
    let (address, root_password) = server_admin(d.server_id).await?;
    let users: Vec<Value> = ddb::list_users(d.id)
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|u| json!({"name": u.username, "replication": u.replication}))
        .collect();
    let params = json!({"address": address, "root_password": root_password.as_str(),
        "database": d.database, "owner": d.username, "users": users,
        "attempt": d.create_attempt, "strict": previous != "failed"});
    let res = operations::send_action(&state, &node, action::DATABASE_DESTROY, params).await;
    match &res {
        Ok(_) => ddb::delete_database(d.id).await,
        Err(_) => ddb::set_database_status(d.id, &previous, Utc::now()).await,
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

impl UserBody {
    /// A replication login only reads: replication forces read-only grants (Orbit's `user_public`).
    fn read_only(&self) -> bool {
        self.read_only || self.replication
    }
}

fn validate_user(b: &UserBody) -> ApiResult<()> {
    if !valid_username(&b.username) {
        return Err(ApiError::validation(
            "username",
            "username must be 1 to 32 letters, digits or _, not starting with a digit",
        ));
    }
    if b.password.is_empty() || b.password.len() > 1024 || b.password.contains(['\0', '\r', '\n']) {
        return Err(ApiError::validation(
            "password",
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
    let d = find(&slug).await?;
    // Orbit's rule: PostgreSQL takes a user's password only as printable ASCII.
    if d.driver == "pgsql" && !body.password.bytes().all(|c| (b' '..=b'~').contains(&c)) {
        return Err(ApiError::validation(
            "password",
            "A PostgreSQL password must contain printable ASCII characters.",
        ));
    }
    if d.status != "active" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {slug} is {}", d.status),
        ));
    }
    let server = settled(&state, &d).await?;
    if ddb::username_elsewhere(server.id, d.id, &body.username).await? {
        return Err(ApiError::conflict(
            "database.name_conflict",
            format!(
                "login {} belongs to another database or is this database's owner",
                body.username
            ),
        ));
    }
    let read_only = body.read_only();
    let input = json!({"database": slug, "username": body.username, "read_only": read_only, "replication": body.replication});
    // No record holds the password until the node made the login: the Operation keeps it, encrypted.
    let payload = json!({"password": body.password});
    let user = NewUser {
        username: body.username,
        read_only,
        replication: body.replication,
    };
    let node = server.node.clone();
    let op = operations::start_with_secret(
        &state,
        &server.node,
        kind::USER_CREATE,
        input,
        &payload,
        move |s, op| user_create_job(s, op, node, slug, user),
    )
    .await?;
    Ok(accepted(op))
}

/// A database user to make, without its password, which its Operation keeps.
struct NewUser {
    username: String,
    read_only: bool,
    replication: bool,
}

/// The password comes from the Operation's encrypted secret; once the node made the login, the user's own encrypted
/// column holds it.
async fn user_create_job(
    state: AppState,
    op: uuid::Uuid,
    node: String,
    slug: String,
    user: NewUser,
) -> JobResult {
    let password = operations::secret(op).await?["password"]
        .as_str()
        .ok_or("the operation's secret holds no password")?
        .to_owned();
    let d = load(&slug).await?;
    let (address, root_password) = server_admin(d.server_id).await?;
    let known = ddb::list_users(d.id)
        .await
        .map_err(db_err)?
        .iter()
        .any(|u| u.username == user.username);
    let params = json!({
        "address": address, "root_password": root_password.as_str(),
        "database": d.database, "owner": d.username, "username": user.username,
        "password": password, "read_only": user.read_only, "replication": user.replication,
        "known_user": known,
    });
    let out = operations::send_action(&state, &node, action::DATABASE_USER_CREATE, params).await?;
    let user = User {
        username: user.username,
        password: crate::db::encrypt(password).await.map_err(db_err)?,
        read_only: user.read_only,
        replication: user.replication,
        created_at: Utc::now(),
    };
    ddb::upsert_user(d.id, &user).await.map_err(db_err)?;
    Ok(out)
}

fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in database operation");
    "database error".into()
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use laravel::Application;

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

    async fn database_node_record(online: bool) {
        db::insert_node("db", "10.0.0.7", &["database".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("db", "database", "active", Utc::now())
            .await
            .unwrap();
        if online {
            db::test_heartbeat("db", Utc::now()).await.unwrap();
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn server_create_validates_and_needs_a_database_node(app: Application) {
        let s = state(&app).await;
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
        database_node_record(false).await;
        let (_, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(body.clone()),
        )
        .await;
        assert_eq!(res["error"]["code"], "database.node_offline");
        db::test_heartbeat("db", Utc::now()).await.unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database_server.create");
        assert_eq!(res["data"]["input"]["address"], "10.0.0.7");
        // The Gateway keeps the admin password encrypted; no Operation holds it.
        let id = ddb::get_server("pg").await.unwrap().unwrap().id;
        let password = ddb::root_password(id, "unused").await.unwrap();
        assert_eq!(password.len(), 2 * ADMIN_PASSWORD_BYTES);
        assert!(
            password
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        crate::api::tests::assert_operations_hold_none_of(&[password.as_str()]).await;
        let (status, res) = call(&s, Method::POST, "/api/v1/database-servers", Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.server_slug_conflict");
        let (_, res) = call(&s, Method::GET, "/api/v1/database-servers/pg", None).await;
        assert_eq!(res["data"]["status"], "pending");
        assert_eq!(res["data"]["databases"], json!([]));
        assert_eq!(res["data"]["databases_count"], 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_server_publishes_only_on_a_private_address(app: Application) {
        let s = state(&app).await;
        for (node, host) in [("public", "203.0.113.5"), ("named", "db.example")] {
            db::insert_node(node, host, &["database".into()], Utc::now())
                .await
                .unwrap();
            db::set_role(node, "database", "active", Utc::now())
                .await
                .unwrap();
            db::record_heartbeat(node, "0.1.0", Utc::now())
                .await
                .unwrap();
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/database-servers",
                Some(json!({"slug": node, "node": node})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
            assert!(ddb::get_server(node).await.unwrap().is_none());
        }
    }

    /// An active server `pg` on online node `db`.
    async fn active_server(_s: &TestState) -> i64 {
        database_node_record(true).await;
        let id = ddb::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_status(id, "active", None, Utc::now())
            .await
            .unwrap();
        id
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_derives_names_and_hides_the_password(app: Application) {
        let s = state(&app).await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-dev", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(res["error"]["code"], "database.server_missing");
        active_server(&s).await;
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
        let password = ddb::get_database("shop-dev")
            .await
            .unwrap()
            .unwrap()
            .password;
        assert_eq!(password.len(), 40);
        assert!(!res.to_string().contains(password.as_str()));
        crate::api::tests::assert_operations_hold_none_of(&[password.as_str()]).await;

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

    #[laravel::test(app = crate::app::testing)]
    async fn users_are_validated_and_never_the_owner_or_a_system_role(app: Application) {
        let s = state(&app).await;
        let server = active_server(&s).await;
        let id = ddb::insert_database(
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
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(id, "active", Utc::now())
            .await
            .unwrap();
        let uri = "/api/v1/database-connections/shop/users";
        for (body, code) in [
            (
                json!({"username": "1a", "password": "p"}),
                "validation.failed",
            ),
            (
                json!({"username": "a", "password": "p\nq"}),
                "validation.failed",
            ),
            (
                json!({"username": "a", "password": ""}),
                "validation.failed",
            ),
            (
                json!({"username": "a", "password": "p", "read_only": "yes"}),
                "validation.failed",
            ),
            (
                json!({"username": "a", "password": "pässword"}),
                "validation.failed",
            ),
            (
                json!({"username": "a", "password": "tab\there"}),
                "validation.failed",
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
        crate::api::tests::assert_operations_hold_none_of(&["secret-pw"]).await;
        assert_eq!(res["data"]["input"]["read_only"], true);
        // A replication login is read-only even when the caller leaves read_only out.
        let (status, res) = call(
            &s,
            Method::POST,
            uri,
            Some(json!({"username": "powersync", "password": "pw", "replication": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(res["data"]["input"]["read_only"], true, "{res}");
        assert_eq!(res["data"]["input"]["replication"], true, "{res}");
    }
    #[laravel::test(app = crate::app::testing)]
    async fn server_update_and_destroy_follow_orbit(app: Application) {
        let s = state(&app).await;
        let uri = "/api/v1/database-servers/pg";
        for (body, field, message) in [
            (
                json!({}),
                "require_password",
                Some("The require password field is required."),
            ),
            (
                json!({"require_password": null}),
                "require_password",
                Some("The require password field is required."),
            ),
            (
                json!({"require_password": false}),
                "require_password",
                Some("The require_password field must be true."),
            ),
            (json!({"require_password": true, "port": 1}), "body", None),
        ] {
            let (status, res) = call(&s, Method::PATCH, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(res["error"]["code"], "validation.failed", "{body}");
            assert!(res["error"]["details"][field].is_array(), "{body}: {res}");
            if let Some(message) = message {
                assert_eq!(res["error"]["details"][field], json!([message]), "{body}");
            }
        }
        let (status, _) = call(
            &s,
            Method::PATCH,
            uri,
            Some(json!({"require_password": true})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(&s, Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let server = active_server(&s).await;
        let (status, res) = call(
            &s,
            Method::PATCH,
            uri,
            Some(json!({"require_password": true})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        let id = ddb::insert_database(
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
        .await
        .unwrap()
        .unwrap();
        let (status, res) = call(&s, Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.server_in_use");
        ddb::delete_database(id).await.unwrap();
        let (status, res) = call(&s, Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database_server.destroy");
        assert_eq!(res["data"]["node"], "db");
        let (_, shown) = call(&s, Method::GET, uri, None).await;
        assert_eq!(shown["data"]["status"], "removing");
        let (status, res) = call(&s, Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "database.server_busy");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn update_only_records_what_a_managed_connection_already_holds(app: Application) {
        let s = state(&app).await;
        let server = active_server(&s).await;
        let id = ddb::insert_database(
            &NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: server,
                database: "shop",
                locale: None,
                username: "shop",
                password: "stored-secret",
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(id, "active", Utc::now())
            .await
            .unwrap();
        let uri = "/api/v1/database-connections/shop";
        for body in [
            json!({}),
            json!({"host": "x"}),
            json!({"port": 0}),
            json!({"driver": "oracle"}),
            json!({"username": 3}),
        ] {
            let (status, _) = call(&s, Method::PATCH, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        for body in [
            json!({"password": "rotated-secret"}),
            json!({"node": null}),
            json!({"port": 5433}),
            json!({"driver": "mysql"}),
            json!({"database": "other"}),
        ] {
            let (status, res) = call(&s, Method::PATCH, uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(
                res["error"]["code"], "database.server_connection_managed",
                "{body}"
            );
        }
        let (status, res) = call(
            &s,
            Method::PATCH,
            uri,
            Some(
                json!({"password": "stored-secret", "node": "db", "port": 5432, "driver": "pgsql"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database.update");
        assert_eq!(res["data"]["status"], "succeeded");
        assert_eq!(res["data"]["result"], json!({"backend": "active"}));
        assert!(!res.to_string().contains("stored-secret"));
        crate::api::tests::assert_operations_hold_none_of(&["stored-secret", "rotated-secret"])
            .await;
        assert_eq!(
            ddb::get_database("shop")
                .await
                .unwrap()
                .unwrap()
                .password
                .as_str(),
            "stored-secret"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn user_list_shows_privileges_and_no_password(app: Application) {
        let s = state(&app).await;
        let uri = "/api/v1/database-connections/shop/users";
        let (status, _) = call(&s, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let server = active_server(&s).await;
        let id = ddb::insert_database(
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
        .await
        .unwrap()
        .unwrap();
        for (name, read_only) in [("writer", false), ("reader", true)] {
            let user = User {
                username: name.into(),
                password: crate::db::encrypt("user-secret".to_owned()).await.unwrap(),
                read_only,
                replication: false,
                created_at: Utc::now(),
            };
            ddb::upsert_user(id, &user).await.unwrap();
        }
        let (status, res) = call(&s, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"][0]["username"], "reader");
        assert_eq!(res["data"][0]["privileges"], "read_only");
        assert_eq!(res["data"][1]["privileges"], "read_write");
        assert_eq!(res["data"][1]["database_connection"], "shop");
        assert_eq!(res["data"][1]["replication"], false);
        assert!(!res.to_string().contains("user-secret"));
    }
}
