//! Database routes: database servers, the databases on them (database connections) and their
//! users.
//!
//! Fields, rules and refusal codes follow Orbit's StoreDatabaseServerRequest,
//! StoreDatabaseConnectionRequest, StoreDatabaseUserRequest, CreateServerDatabaseAction,
//! MysqlNames, ValkeyAcl and DatabaseUserPrivileges, across
//! PostgreSQL 18 (`pgsql`), MySQL 8.4 (`mysql`) and Valkey 8.1 (`redis`). As in Orbit, the
//! Hub generates each server's admin password and keeps it encrypted; servers publish on the
//! node's private address and on the Instance bridge. Reads, writes and imports live in `sql` and
//! `import`.

pub mod import;
#[cfg(test)]
mod lifecycle_tests;
mod pool;
mod sql;
pub mod transfer;
#[cfg(test)]
mod transfer_tests;

use std::time::Duration;

use axum::{
    Extension, Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, http::middleware::Timeout};
use orbit_extension::DatabaseCredentialTarget;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit,
    private_address,
};
use crate::locks::{Key, ResourceKind};
use crate::{
    AppState,
    access::{self, Caller},
    db::{
        self,
        databases::{
            self as ddb, Database, DatabaseTaken, NewDatabase, PoolSpec, Server,
            ServerRemovalRefused, ServerTaken, User,
        },
        instances as idb, projects as pdb,
    },
    measured,
    operations::{self, JobResult},
    secret,
};

pub use orbit_hub_core::operations::kinds::databases as kind;

/// Pinned image tags and default ports per database engine.
const POSTGRES_TAG: &str = "18";
const MYSQL_TAG: &str = "8.4";
const VALKEY_TAG: &str = "8.1";

fn default_tag(driver: &str) -> Option<&'static str> {
    match driver {
        "pgsql" => Some(POSTGRES_TAG),
        "mysql" => Some(MYSQL_TAG),
        "redis" => Some(VALKEY_TAG),
        _ => None,
    }
}

fn default_port(driver: &str) -> Option<u16> {
    match driver {
        "pgsql" => Some(5432),
        "mysql" => Some(3306),
        "redis" => Some(6379),
        _ => None,
    }
}

/// Orbit's generated password length.
const PASSWORD_LENGTH: usize = 40;
/// Identifier limits.
const PG_DATABASE_MAX_LENGTH: usize = 63;
const MYSQL_DATABASE_MAX_LENGTH: usize = 64;
const USER_MAX_LENGTH: usize = 32;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("database:server:list", "/database-servers", server_list);
    route.post("database:server:create", "/database-servers", server_create);
    route.get(
        "database:server:show",
        "/database-servers/{server}",
        server_show,
    );
    route.patch(
        "database:server:update",
        "/database-servers/{server}",
        server_update,
    );
    route.delete(
        "database:server:destroy",
        "/database-servers/{server}",
        server_destroy,
    );
    route.post(
        "database:server:restart",
        "/database-servers/{server}/restart",
        server_restart,
    );
    route.post(
        "database:server:transfer",
        "/database-servers/{server}/transfer",
        transfer::start,
    );
    route.get("database:list", "/database-connections", list);
    route.post("database:create", "/database-connections", create);
    route.post(
        "database:register",
        "/database-connections/register",
        register,
    );
    route.get("database:show", "/database-connections/{database}", show);
    route.patch(
        "database:update",
        "/database-connections/{database}",
        update,
    );
    route.delete(
        "database:destroy",
        "/database-connections/{database}",
        destroy,
    );
    route.get(
        "database:test-pool:show",
        "/database-connections/{database}/test-pool",
        pool::show,
    );
    route.post(
        "database:test-pool:lease",
        "/database-connections/{database}/test-pool/lease",
        pool::lease,
    );
    route.delete(
        "database:test-pool:release",
        "/database-connections/{database}/test-pool/leases/{lease}",
        pool::release,
    );
    route.post(
        "database:test-pool:cleanup",
        "/database-connections/{database}/test-pool/cleanup",
        pool::cleanup,
    );
    route.get(
        "database:user:list",
        "/database-connections/{database}/users",
        user_list,
    );
    route.post(
        "database:user:create",
        "/database-connections/{database}/users",
        user_create,
    );
    // Give admission and response handling room outside the node's reply deadline.
    let read_timeout = Timeout::after(operations::DATABASE_READ_TIMEOUT + Duration::from_secs(10));
    route
        .get(
            "database:tables",
            "/database-connections/{database}/tables",
            sql::tables,
        )
        .middleware(read_timeout);
    route
        .post(
            "database:query",
            "/database-connections/{database}/query",
            sql::query,
        )
        .middleware(read_timeout);
    route
        .post(
            "database:import",
            "/database-connections/{database}/import",
            import::import,
        )
        .middleware(import::LimitBody::none())
        .middleware(import::upload_timeout());
    route.http_only("database:import");
}

// ---- names ----

pub use crate::validation::database_slug;
use database_slug as valid_slug;

/// Orbit's `MysqlNames`: lowercase, anything but letters, digits and `_` becomes `_`, and a
/// name over the limit keeps its start plus `_` and 8 hex digits of its SHA-1. When `escape_grant`
/// is true (MySQL databases), each `_` counts double so the grant-escaped name (`\_`) fits `max`.
pub fn managed_name(name: &str, max: usize, escape_grant: bool) -> String {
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
    let extra = if escape_grant {
        name.bytes().filter(|&b| b == b'_').count()
    } else {
        0
    };
    if name.len() + extra <= max {
        return name;
    }
    let hash = sha1_smol::Sha1::from(name.as_bytes()).digest().to_string();
    let mut prefix = max - 9;
    if escape_grant {
        while prefix
            + 10
            + name.as_bytes()[..prefix]
                .iter()
                .filter(|&&b| b == b'_')
                .count()
            > max
        {
            prefix -= 1;
        }
    }
    format!("{}_{}", &name[..prefix], &hash[..8])
}

/// The test database of an Instance-owned MySQL `database`. Its grant-escaped name leaves room
/// for the grant-escaped worker suffix `\_test\_32`, so every worker's `GRANT` target (its name
/// with each `_` escaped) fits MySQL's 64 bytes.
fn mysql_test_database(database: &str) -> String {
    let worker_suffix = format!("_test_{}", pool::MAX_PROCESSES);
    let escaped_suffix = worker_suffix.len() + worker_suffix.matches('_').count();
    managed_name(
        &format!("{database}_test"),
        MYSQL_DATABASE_MAX_LENGTH - escaped_suffix,
        true,
    )
}

pub fn limited_name(name: &str, max: usize) -> String {
    managed_name(name, max, false)
}

/// Orbit's `DatabaseUserPrivileges::USERNAME_PATTERN`.
pub fn valid_username(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Names PostgreSQL keeps for itself (Orbit's `DatabaseUserPrivileges::reserved`).
#[cfg(test)]
pub fn reserved(name: &str) -> bool {
    reserved_for("pgsql", name)
}

/// Engine-specific reserved login names.
pub fn reserved_for(driver: &str, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    match driver {
        "pgsql" => {
            [
                "postgres",
                "public",
                "none",
                "current_user",
                "session_user",
                "current_role",
                "system_user",
            ]
            .contains(&lower.as_str())
                || lower.starts_with("pg_")
        }
        "mysql" => {
            lower.starts_with("mysql")
                || ["root", "mysql", "sys", "public", "mariadb"].contains(&lower.as_str())
        }
        "redis" => lower == "default",
        _ => false,
    }
}

/// Databases PostgreSQL keeps for itself (Orbit's Rust Hub `database/create.rs`
/// `system_database`).
#[cfg(test)]
pub fn system_database(name: &str) -> bool {
    system_database_for("pgsql", name)
}

/// Engine-specific reserved database names.
pub fn system_database_for(driver: &str, name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    match driver {
        "pgsql" => lower == "postgres" || lower.starts_with("template"),
        "mysql" => {
            ["mysql", "sys", "information_schema", "performance_schema"].contains(&lower.as_str())
        }
        _ => false,
    }
}

/// Validates Valkey ACL key patterns (`DatabaseConnectionFieldRules` / `ValkeyAcl`): 1..=32 items,
/// 1..=255 printable ASCII bytes without spaces, not starting with `~`, `%`, `&`, `*`, `?`, `[` or `\`.
fn validate_valkey_patterns(patterns: &[String]) -> ApiResult<()> {
    if patterns.is_empty() || patterns.len() > 32 {
        return Err(ApiError::validation(
            "patterns",
            "patterns must contain between 1 and 32 key patterns",
        ));
    }
    for p in patterns {
        let valid = (1..=255).contains(&p.len())
            && p.bytes().all(|b| (0x21..=0x7e).contains(&b))
            && !p.starts_with(['~', '%', '&', '*', '?', '[', '\\']);
        if !valid {
            return Err(ApiError::validation(
                "patterns",
                "each pattern must be 1 to 255 printable non-space ASCII characters not starting with ~, %, &, *, ?, [ or \\",
            ));
        }
    }
    Ok(())
}

/// Validates Valkey ACL `allow` entries (`ValkeyAcl`): 1..=64 items, `@category` (not `@all` or
/// `@scripting`) or `command` / `command|subcommand`, lowercase ASCII.
fn validate_valkey_allow(allow: &[String]) -> ApiResult<()> {
    fn valid_cmd(part: &str) -> bool {
        let bytes = part.as_bytes();
        !bytes.is_empty()
            && bytes[0].is_ascii_lowercase()
            && bytes.iter().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
            })
    }
    if allow.is_empty() || allow.len() > 64 {
        return Err(ApiError::validation(
            "allow",
            "allow must contain between 1 and 64 commands or categories",
        ));
    }
    for entry in allow {
        if entry.is_empty() || entry.len() > 128 {
            return Err(ApiError::validation("allow", "invalid Valkey allow rule"));
        }
        if let Some(cat) = entry.strip_prefix('@') {
            if cat.is_empty()
                || !cat.bytes().all(|b| b.is_ascii_lowercase())
                || matches!(entry.as_str(), "@all" | "@scripting")
            {
                return Err(ApiError::validation(
                    "allow",
                    "allow category must be lowercase @<category> and cannot be @all or @scripting",
                ));
            }
        } else {
            let valid = match entry.split_once('|') {
                Some((cmd, sub)) => !sub.contains('|') && valid_cmd(cmd) && valid_cmd(sub),
                None => valid_cmd(entry),
            };
            if !valid {
                return Err(ApiError::validation(
                    "allow",
                    "allow command must match command or command|subcommand in lowercase ASCII",
                ));
            }
        }
    }
    Ok(())
}

/// Builds Orbit's Valkey ACL rule string (`ValkeyAcl::rules`).
pub fn build_valkey_acl_rules(patterns: &[String], allow: &[String]) -> String {
    let pats = patterns
        .iter()
        .map(|p| format!("~{p}"))
        .collect::<Vec<_>>()
        .join(" ");
    let cmds = allow
        .iter()
        .map(|a| format!("+{a}"))
        .collect::<Vec<_>>()
        .join(" ");
    format!("on {pats} resetchannels -@all {cmds} -@admin -@dangerous -function -script")
}

/// Validates optional Valkey logical database index (`0..=999`, default `"0"`).
fn valkey_database_index(value: Option<&Value>) -> ApiResult<String> {
    match value {
        None | Some(Value::Null) => Ok("0".to_owned()),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v <= 999 => Ok(v.to_string()),
            _ => Err(ApiError::validation(
                "database",
                "database must be an integer between 0 and 999",
            )),
        },
        Some(Value::String(s)) => match s.parse::<u16>() {
            Ok(v) if v <= 999 && v.to_string() == *s => Ok(s.clone()),
            _ => Err(ApiError::validation(
                "database",
                "database must be an integer between 0 and 999",
            )),
        },
        Some(_) => Err(ApiError::validation(
            "database",
            "database must be an integer between 0 and 999",
        )),
    }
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
    v["default_open"] = json!(false);
    v["databases_count"] = json!(ddb::count_databases(s.id).await?);
    Ok(v)
}

async fn find_server(slug: &str) -> ApiResult<Server> {
    ddb::get_server(slug).await?.ok_or_else(|| no_server(slug))
}

fn no_server(slug: &str) -> ApiError {
    ApiError::not_found(format!("database server {slug} not found"))
}

/// The node exists, holds an active database role and is online.
async fn database_node(state: &AppState, node: &str) -> ApiResult<db::Node> {
    let n = db::get_node(node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    require_database_role(&n)?;
    require_database_online(state, &n)?;
    Ok(n)
}

/// `409 database.node_role_missing` unless node `n` holds an active `database` role. A relocation target takes the role
/// only while it prepares, so its admission checks the rest first ([`require_database_online`]) and this once the role
/// is there.
pub fn require_database_role(n: &db::Node) -> ApiResult<()> {
    if n.roles
        .iter()
        .any(|r| r.role == "database" && r.status == "active")
    {
        return Ok(());
    }
    Err(ApiError::conflict(
        "database.node_role_missing",
        format!("node {} has no active database role", n.name),
    ))
}

/// `409 database.node_offline` unless node `n` is online, whatever roles it holds.
pub fn require_database_online(state: &AppState, n: &db::Node) -> ApiResult<()> {
    super::require_online_at_request(state, n, || {
        ApiError::conflict(
            "database.node_offline",
            format!("node {} is offline", n.name),
        )
    })
}

/// `409 operation.target_busy` while a `database` role relocation moves the servers of `node`, as its source or its
/// target: no new server lands there and no independent transfer moves one in or out until it ends. The relocation's
/// own transfers run inside its Operation and pass no admission.
pub(super) async fn refuse_during_relocation(node: &str) -> ApiResult<()> {
    if db::role_relocation_running("database", Some(node)).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("A database role relocation moves the database servers of node {node}."),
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

fn validate_server(b: &ServerBody) -> ApiResult<(&'static str, &'static str, i64)> {
    if !valid_slug(&b.slug) {
        return Err(ApiError::validation(
            "slug",
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    let driver = match b.driver.as_deref().unwrap_or("pgsql") {
        "pgsql" => "pgsql",
        "mysql" => "mysql",
        "redis" => "redis",
        _ => {
            return Err(ApiError::validation(
                "driver",
                "driver must be pgsql, mysql or redis",
            ));
        }
    };
    let expected_tag = default_tag(driver).expect("validated driver");
    if b.tag.as_deref().is_some_and(|t| t != expected_tag) {
        return Err(ApiError::validation(
            "tag",
            format!("tag must be {expected_tag} for driver {driver}"),
        ));
    }
    if b.port == Some(0) {
        return Err(ApiError::validation(
            "port",
            "port must be between 1 and 65535",
        ));
    }
    let port = i64::from(
        b.port
            .unwrap_or_else(|| default_port(driver).expect("validated driver")),
    );
    Ok((driver, expected_tag, port))
}

/// Holds `server_id` for one database Operation (`409 operation.target_busy`), matching Orbit's
/// `database_server:{id}` fence.
pub(super) fn claim_server(state: &AppState, server_id: i64) -> ApiResult<crate::locks::Claim> {
    let key = Key::new(ResourceKind::DatabaseServer, server_id.to_string());
    state.locks.try_claim([key]).map_err(|_| {
        ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        )
    })
}

/// Refuses a database Operation when SQLite already records a running Operation on `server_id`
/// (`409 operation.target_busy`). Call inside the admission transaction together with
/// [`claim_server`] and [`operations::record`].
pub(super) async fn ensure_no_running_server_op(server_id: i64) -> ApiResult<()> {
    if ddb::has_running_server_operation(server_id, kind::SERVER_FENCED).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        ));
    }
    Ok(())
}

/// Refuses a read while a server Operation holds `server_id` (`409 operation.target_busy`). The
/// read takes no fence of its own on the server, as Orbit fences each read separately.
pub(super) async fn ensure_server_free(state: &AppState, server_id: i64) -> ApiResult<()> {
    if state.locks.held(&crate::locks::Key::new(
        crate::locks::ResourceKind::DatabaseServer,
        server_id.to_string(),
    )) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        ));
    }
    ensure_no_running_server_op(server_id).await
}

async fn server_create(
    state: Inject<AppState>,
    body: Result<Json<ServerBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (driver, tag, port) = validate_server(&body)?;
    let address = private_address(&database_node(&state, &body.node).await?)?;
    let password = admin_password()?;
    let (op, claim) = super::transaction(async || {
        refuse_during_relocation(&body.node).await?;
        let id = ddb::upsert_server_in_tx(&body.slug, driver, &body.node, tag, port, Utc::now())
            .await?
            .map_err(|taken| match taken {
                ServerTaken::Slug => ApiError::conflict(
                    "database.server_slug_conflict",
                    format!(
                        "Database server [{}] already exists, or differs in Node, driver, tag or port.",
                        body.slug
                    ),
                ),
                ServerTaken::ServerPort(other) => ApiError::conflict(
                    "database.server_port_in_use",
                    format!(
                        "Database server [{other}] on Node [{}] already publishes port {port}.",
                        body.node
                    ),
                ),
                ServerTaken::Port(process) => ApiError::conflict(
                    "database.server_port_in_use",
                    format!(
                        "Process [{process}] on Node [{}] already publishes port {port}.",
                        body.node
                    ),
                ),
            })?;
        let claim = claim_server(&state, id)?;
        ensure_no_running_server_op(id).await?;
        // A retry keeps the password the first start made the data with.
        ddb::root_password(id, &password).await?;
        let input = json!({"server_id": id, "slug": body.slug, "node": body.node, "driver": driver, "tag": tag,
            "port": port, "address": address.to_string()});
        let op = operations::record(&body.node, kind::SERVER_CREATE, input).await?;
        Ok((op, claim))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, {
        let (node, address) = (body.node.clone(), address.to_string());
        move |s| async move { server_create_job(s, node, body.slug, address).await }
    });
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

/// Formats the active ACL users a fresh Valkey container needs.
async fn valkey_users_param(server_id: i64) -> Result<Vec<Value>, String> {
    let users = ddb::valkey_acl_users(server_id).await.map_err(db_err)?;
    Ok(users.into_iter().map(|(username, password, rules)| {
        json!({"username": username, "password": password.as_str(), "rules": rules})
    }).collect())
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
    let params = server_create_params(&server, &address, password.as_str()).await?;
    let res = operations::send_action(&state, &node, action::DATABASE_SERVER_CREATE, params).await;
    let now = Utc::now();
    match &res {
        Ok(out) => {
            let address = out["addresses"][0].as_str().unwrap_or_default();
            ddb::set_server_bindings(
                server.id,
                address,
                out["bridge_address"].as_str(),
                out["lan_address"].as_str(),
                now,
            )
            .await
        }
        Err(_) => ddb::set_server_status(server.id, "failed", None, now).await,
    }
    .map_err(db_err)?;
    res
}

/// The `database_server.create` params of `server`, published on `address`.
async fn server_create_params(
    server: &ddb::Server,
    address: &str,
    password: &str,
) -> Result<Value, orbit_proto::ActionError> {
    server_params_on(server, &server.node, address, password).await
}

/// The `database_server.create` params of `server` running on `node`, published on `address` and on `node`'s private
/// LAN address when it records one.
async fn server_params_on(
    server: &ddb::Server,
    node: &str,
    address: &str,
    password: &str,
) -> Result<Value, orbit_proto::ActionError> {
    let mut params = json!({"driver": server.driver, "slug": server.slug, "tag": server.tag, "port": server.port,
        "address": address, "password": password});
    let node = db::get_node(node).await.map_err(db_err)?;
    if let Some(lan_address) = node
        .as_ref()
        .and_then(|n| n.lan_ip.as_deref())
        .and_then(crate::lan::private_host)
    {
        params["lan_address"] = json!(lan_address);
    }
    if server.driver == "redis" {
        params["users"] = json!(valkey_users_param(server.id).await?);
    }
    Ok(params)
}

/// Runs `database_server.create` again on an active server, so it publishes on the node's Instance bridge as it is
/// now: the bridge came or went after the server started. The agent recreates the container on its kept volume only
/// when its binds changed. Records the addresses it binds; a failure leaves the server's record as it was.
///
/// It holds the server's `database_server:{id}` fence while it runs, as every server Operation does, so it never
/// writes the server (a Valkey ACL included) while another Operation changes it. A server another Operation holds is
/// skipped (`"skipped": "operation.target_busy"`): its record keeps the old bridge, so the next converge binds it.
/// The send is the job's step `rebind-<id>`, so a job resumed after a Hub restart sends the same order again.
pub async fn rebind_server(state: &AppState, server: &ddb::Server) -> JobResult {
    let skipped = |why: &str| Ok(json!({"slug": server.slug, "skipped": why}));
    let Ok(_fence) = state.locks.try_claim([crate::locks::Key::new(
        crate::locks::ResourceKind::DatabaseServer,
        server.id.to_string(),
    )]) else {
        return skipped("operation.target_busy");
    };
    if ddb::has_running_server_operation(server.id, kind::SERVER_FENCED)
        .await
        .map_err(db_err)?
    {
        return skipped("operation.target_busy");
    }
    // Read again under the fence: an Operation that ended since the caller listed it may have closed the server.
    let Some(server) = ddb::get_server_by_id(server.id)
        .await
        .map_err(db_err)?
        .filter(|s| s.status == "active")
    else {
        return skipped("server.inactive");
    };
    let address = server
        .address
        .as_deref()
        .ok_or_else(|| format!("database server {} records no address", server.slug))?;
    let password = ddb::admin_password(server.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} has no admin password", server.slug))?;
    let mut params = server_create_params(&server, address, password.as_str()).await?;
    params["rebind"] = json!(true);
    let step = format!("rebind-{}", server.id);
    let out = operations::send_step(
        state,
        &server.node,
        action::DATABASE_SERVER_CREATE,
        &step,
        params,
    )
    .await
    .map_err(|e| format!("database server {}: {e}", server.slug))?;
    if out["rebound"].as_bool() == Some(false) {
        return skipped("external_container");
    }
    let bound = out["addresses"][0].as_str().unwrap_or(address);
    ddb::set_server_bindings(
        server.id,
        bound,
        out["bridge_address"].as_str(),
        out["lan_address"].as_str(),
        Utc::now(),
    )
    .await
    .map_err(db_err)?;
    Ok(json!({"slug": server.slug, "bridge_address": out["bridge_address"]}))
}

/// A database of this family, for its job.
async fn load(slug: &str) -> Result<Database, String> {
    ddb::get_database(slug)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database {slug} was removed"))
}

/// The server record, private address, and encrypted admin password of a database's server.
async fn server_admin(
    server_id: i64,
) -> Result<(Server, String, crate::db::Encrypted<String>), String> {
    let server = ddb::get_server_by_id(server_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {server_id} was removed"))?;
    let address = server
        .address
        .clone()
        .ok_or_else(|| format!("database server {} has no address yet", server.slug))?;
    let root_password = ddb::admin_password(server.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} has no admin password", server.slug))?;
    Ok((server, address, root_password))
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

/// Managed Valkey servers require passwords from creation. Confirm the setting without an order.
async fn server_update(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let fields = body
        .as_object()
        .ok_or_else(|| ApiError::validation("body", "the body must be a JSON object"))?;
    if let Some(key) = fields.keys().find(|k| *k != "require_password") {
        return Err(ApiError::validation("body", format!("unknown field {key}")));
    }
    let refused = match fields.get("require_password") {
        None | Some(Value::Null) => Some("The require password field is required."),
        Some(Value::Bool(true)) => None,
        Some(_) => Some("The require_password field must be true."),
    };
    if let Some(message) = refused {
        return Err(ApiError::validation("require_password", message));
    }
    let server = find_server(&slug).await?;
    if server.driver != "redis" {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            format!(
                "Only a redis server supports require_password; {} is {}.",
                server.slug, server.driver
            ),
        ));
    }
    if server.status != "active" {
        return Err(ApiError::conflict(
            "database.server_inactive",
            format!("database server {} is {}", server.slug, server.status),
        ));
    }
    database_node(&state, &server.node).await?;
    ensure_server_free(&state, server.id).await?;
    Ok(data(server_view(server).await?))
}

/// Orbit's `database:server:destroy`: removes an unused server's container; its data volume stays on the node.
async fn server_destroy(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let server = find_server(&slug).await?;
    database_node(&state, &server.node).await?;
    let (previous, op, claim) = super::transaction(async || {
        let previous = ddb::begin_server_removal_in_tx(server.id, Utc::now())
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
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        let input = json!({"server_id": server.id, "slug": server.slug, "node": server.node, "driver": server.driver,
            "previous": previous});
        let op = operations::record(&server.node, kind::SERVER_DESTROY, input).await?;
        Ok((previous, op, claim))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        server_destroy_job(&s, &server, &previous).await
    });
    Ok(accepted(op))
}

/// A person restarts a server: its container is made anew on its data, with the command that servers have now. Orbit restarts none by
/// itself, so this is how one from before gets what only a start can bring, such as the library that counts slow queries.
async fn server_restart(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let server = find_server(&slug).await?;
    database_node(&state, &server.node).await?;
    let (server, op, claim) = super::transaction(async || {
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        refuse_during_relocation(&server.node).await?;
        // An Operation that ended since may have closed or moved it.
        let server = ddb::get_server_by_id(server.id)
            .await?
            .filter(|now| now.status == "active" && now.node == server.node)
            .ok_or_else(|| {
                ApiError::conflict(
                    "database.server_inactive",
                    format!("database server {slug} is not active"),
                )
            })?;
        let input = json!({"server_id": server.id, "slug": server.slug, "node": server.node, "driver": server.driver});
        let op = operations::record(&server.node, kind::SERVER_RESTART, input).await?;
        Ok((server, op, claim))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        server_restart_job(&s, &server).await
    });
    Ok(accepted(op))
}

/// The server stays active whatever happens: when the new container does not answer, the node has the one from before run again. Only an
/// answer that says so is a restart. An agent that does not know the action has left the server as it was.
async fn server_restart_job(state: &AppState, server: &Server) -> JobResult {
    let (server, address, password) = server_admin(server.id).await?;
    let params = server_create_params(&server, &address, password.as_str()).await?;
    let outdated = || {
        operations::JobError::coded(
            "database.agent_upgrade_required",
            format!(
                "Orbit Agent on {} is too old to restart a database server, so {} was not restarted. Update the node's orbit-agent Tool first.",
                server.node, server.slug
            ),
        )
    };
    let out = operations::send_action(state, &server.node, action::DATABASE_SERVER_RESTART, params)
        .await
        .map_err(|error| match error.code() {
            "action.unknown" => outdated(),
            _ => error,
        })?;
    if out["restarted"] != true {
        return Err(outdated());
    }
    let bound = out["addresses"][0].as_str().unwrap_or(&address);
    let (bridge, lan) = (out["bridge_address"].as_str(), out["lan_address"].as_str());
    ddb::set_server_bindings(server.id, bound, bridge, lan, Utc::now())
        .await
        .map_err(db_err)?;
    Ok(out)
}

async fn server_destroy_job(state: &AppState, server: &Server, previous: &str) -> JobResult {
    let params = json!({"driver": server.driver, "slug": server.slug});
    let result =
        operations::send_action(state, &server.node, action::DATABASE_SERVER_DESTROY, params).await;
    match result {
        Ok(receipt) => {
            if let Err(error) = ddb::delete_server(server.id).await {
                // The container is gone. Keep the record unavailable and allow a destroy retry.
                ddb::set_server_status(server.id, "failed", None, Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(db_err(error).into());
            }
            Ok(receipt)
        }
        Err(error) => {
            ddb::set_server_status(server.id, previous, None, Utc::now())
                .await
                .map_err(db_err)?;
            Err(error)
        }
    }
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
    view_on(d, server.as_ref()).await
}

/// `d` on its `server`.
async fn view_on(d: Database, server: Option<&Server>) -> crate::db::Result<Value> {
    let users = ddb::list_users(d.id).await?;
    let mut v = json!(d);
    v["server"] = json!(server.map(|s| &s.slug));
    v["node"] = json!(server.map(|s| &s.node));
    v["port"] = json!(server.map(|s| s.port));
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
    database: Option<Value>,
    patterns: Option<Vec<String>>,
    allow: Option<Vec<String>>,
}

fn test_database_system_conflict(name: &str) -> bool {
    let prefix = name.to_ascii_lowercase();
    prefix.starts_with("template")
        || [
            "mysql",
            "sys",
            "performance_schema",
            "information_schema",
            "postgres",
            "template",
        ]
        .iter()
        .any(|system| system.starts_with(&prefix))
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
    if let Some(n) = body.test_processes
        && !(1..=pool::MAX_PROCESSES).contains(&n)
    {
        return Err(ApiError::validation(
            "test_processes",
            format!(
                "test_processes must be an integer between 1 and {}",
                pool::MAX_PROCESSES
            ),
        ));
    }
    let owner_instance = match body.instance_id {
        Some(id) => {
            let inst = idb::get(id)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
            let proj = pdb::get_project_by_id(inst.project_id)
                .await?
                .ok_or_else(|| {
                    ApiError::not_found(format!("project {} not found", inst.project_id))
                })?;
            Some((inst, proj))
        }
        None => None,
    };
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

    let mut test_database: Option<String> = None;
    let mut test_processes: Option<i64> = None;

    let (database, username, password, acl_rules): (String, String, String, Option<String>) =
        match server.driver.as_str() {
            "pgsql" => {
                if body.patterns.is_some() || body.allow.is_some() || body.database.is_some() {
                    return Err(ApiError::validation(
                        "body",
                        "patterns, allow and database are only supported for redis servers",
                    ));
                }
                let database = if owner_instance.is_some() {
                    limited_name(&body.slug, PG_DATABASE_MAX_LENGTH - "_test_test_32".len())
                } else {
                    limited_name(&body.slug, PG_DATABASE_MAX_LENGTH)
                };
                if owner_instance.is_some() {
                    let test = format!("{database}_test");
                    if test_database_system_conflict(&test) {
                        return Err(ApiError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "database.system_database",
                            format!("{test} conflicts with a system database"),
                        ));
                    }
                    test_database = Some(test);
                    test_processes = Some(body.test_processes.unwrap_or(pool::DEFAULT_PROCESSES));
                }
                if system_database_for("pgsql", &database) {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.system_database",
                        format!("{database} is a system database"),
                    ));
                }
                // Identical PostgreSQL Instance-owned retry repairs any missing test pool databases.
                if let Some((inst, _)) = &owner_instance
                    && let Some(existing) = ddb::get_database(&body.slug).await?
                    && existing.status == "active"
                    && existing.server_id == server.id
                    && existing.owner_instance_id == Some(inst.id)
                    && existing.database == database
                    && existing.test_database == test_database
                    && existing.test_processes == test_processes
                    && existing.locale == body.locale
                {
                    let (op, claim) = super::transaction(async || {
                        let current = find_server(&server.slug).await?;
                        if current.status != "active" {
                            return Err(ApiError::conflict(
                                "database.server_inactive",
                                format!("database server {} is {}", current.slug, current.status),
                            ));
                        }
                        let claim = claim_server(&state, server.id)?;
                        ensure_no_running_server_op(server.id).await?;
                        let input = json!({
                            "server_id": server.id,
                            "slug": existing.slug,
                            "server": server.slug,
                            "driver": server.driver,
                            "database": existing.database,
                            "username": existing.username,
                            "locale": existing.locale,
                            "owner_instance_id": existing.owner_instance_id,
                            "test_database": existing.test_database,
                            "test_processes": existing.test_processes,
                            "repair": true,
                            "reserved": false,
                        });
                        let op = operations::record(&server.node, kind::CREATE, input).await?;
                        Ok((op, claim))
                    })
                    .await?;
                    let slug = existing.slug.clone();
                    operations::run_held(&state, op.clone(), claim, {
                        let node = server.node.clone();
                        move |s| async move {
                            let run = CreateRun {
                                reserved: false,
                                repair: true,
                            };
                            create_job(s, node, slug, run).await
                        }
                    });
                    return Ok(accepted(op));
                }
                // An Instance's own owner; the admission transaction swaps in its active shared owner if it has one.
                let (username, password) = if let Some((inst, proj)) = &owner_instance {
                    let u = limited_name(&format!("{}_{}", proj.slug, inst.name), USER_MAX_LENGTH);
                    if reserved_for("pgsql", &u) {
                        return Err(reserved_error(&u));
                    }
                    (u, generated_password()?)
                } else {
                    let u = limited_name(&body.slug, USER_MAX_LENGTH);
                    if reserved_for("pgsql", &u) {
                        return Err(reserved_error(&u));
                    }
                    (u, generated_password()?)
                };
                (database, username, password, None)
            }
            "mysql" => {
                if body.patterns.is_some() || body.allow.is_some() || body.database.is_some() {
                    return Err(ApiError::validation(
                        "body",
                        "patterns, allow and database are only supported for redis servers",
                    ));
                }
                if body.locale.is_some() {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.driver_unsupported",
                        "Database locale requires a PostgreSQL Database server.",
                    ));
                }
                let database = managed_name(&body.slug, MYSQL_DATABASE_MAX_LENGTH, true);
                if owner_instance.is_some() {
                    let test = mysql_test_database(&database);
                    if test_database_system_conflict(&test) {
                        return Err(ApiError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "database.system_database",
                            format!("{test} conflicts with a system database"),
                        ));
                    }
                    test_database = Some(test);
                    test_processes = Some(body.test_processes.unwrap_or(pool::DEFAULT_PROCESSES));
                }
                if system_database_for("mysql", &database) {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.system_database",
                        format!("{database} is a system database"),
                    ));
                }
                // An Instance's own owner; the admission transaction swaps in its active shared owner if it has one.
                let (username, password) = if let Some((inst, proj)) = &owner_instance {
                    let u = limited_name(&format!("{}_{}", proj.slug, inst.name), USER_MAX_LENGTH);
                    if reserved_for("mysql", &u) {
                        return Err(reserved_error(&u));
                    }
                    (u, generated_password()?)
                } else {
                    let u = limited_name(&body.slug, USER_MAX_LENGTH);
                    if reserved_for("mysql", &u) {
                        return Err(reserved_error(&u));
                    }
                    (u, generated_password()?)
                };
                (database, username, password, None)
            }
            "redis" => {
                if owner_instance.is_some() {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.driver_unsupported",
                        format!(
                            "Database server [{}] is a Valkey server, which holds no Instance databases.",
                            server.slug
                        ),
                    ));
                }
                if body.locale.is_some() {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.driver_unsupported",
                        "Database locale requires a PostgreSQL Database server.",
                    ));
                }
                if reserved_for("redis", &body.slug) {
                    return Err(reserved_error(&body.slug));
                }
                let patterns = body.patterns.as_deref().ok_or_else(|| {
                    ApiError::validation("patterns", "patterns is required for a redis connection")
                })?;
                validate_valkey_patterns(patterns)?;
                let allow = body.allow.as_deref().ok_or_else(|| {
                    ApiError::validation("allow", "allow is required for a redis connection")
                })?;
                validate_valkey_allow(allow)?;
                let db_index = valkey_database_index(body.database.as_ref())?;
                let rules = build_valkey_acl_rules(patterns, allow);
                (
                    db_index,
                    body.slug.clone(),
                    generated_password()?,
                    Some(rules),
                )
            }
            other => {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "database.driver_unsupported",
                    format!("unsupported database server driver {other}"),
                ));
            }
        };

    let (op, claim, run) = super::transaction(async || {
        let current = find_server(&server.slug).await?;
        if current.status != "active" {
            return Err(ApiError::conflict(
                "database.server_inactive",
                format!("database server {} is {}", current.slug, current.status),
            ));
        }
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        // The identical request after a failed create runs it again on the same record (Orbit's
        // RetryDatabaseCreateAction): its database names and recorded credentials. The per-server fence keeps any other run of the record out.
        if let Some(existing) = ddb::get_database(&body.slug).await?
            && existing.status == "failed"
            && existing.updated_at >= Utc::now() - chrono::TimeDelta::hours(RETRY_HOURS)
            && existing.server_id == server.id
            && existing.driver == server.driver
            && existing.owner_instance_id == owner_instance.as_ref().map(|(i, _)| i.id)
            && existing.database == database
            && existing.locale == body.locale
            && existing.test_database == test_database
            && existing.test_processes == test_processes
            && existing.acl_rules == acl_rules
        {
            let run = CreateRun {
                reserved: false,
                repair: false,
            };
            ddb::set_database_status(existing.id, "pending", Utc::now()).await?;
            let input = json!({
                "server_id": server.id,
                "slug": existing.slug,
                "server": server.slug,
                "driver": server.driver,
                "database": existing.database,
                "username": existing.username,
                "locale": existing.locale,
                "owner_instance_id": existing.owner_instance_id,
                "test_database": existing.test_database,
                "test_processes": existing.test_processes,
                "reserved": false,
                "retry": true,
            });
            let op = operations::record(&server.node, kind::CREATE, input).await?;
            return Ok((op, claim, run));
        }
        // One owner per Instance per server (Orbit's `credentials`): an active database of the Instance proved it.
        let shared = match &owner_instance {
            Some((inst, _)) => ddb::owner_for_instance(server.id, inst.id).await?,
            None => None,
        };
        let shared_owner = shared.is_some();
        let (username, password) = shared.map_or_else(
            || (username.clone(), password.clone()),
            |(u, pw)| (u, pw.as_str().to_owned()),
        );
        let pool_spec = owner_instance.as_ref().and_then(|(inst, _)| {
            test_database
                .as_deref()
                .zip(test_processes)
                .map(|(td, tp)| PoolSpec {
                    owner_instance_id: inst.id,
                    test_database: td,
                    test_processes: tp,
                    shared_owner,
                })
        });
        ddb::insert_database_with_pool_in_tx(
            &NewDatabase {
                slug: &body.slug,
                driver: &server.driver,
                server_id: server.id,
                database: &database,
                locale: body.locale.as_deref(),
                username: &username,
                password: &password,
                acl_rules: acl_rules.as_deref(),
            },
            pool_spec.as_ref(),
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
        let input = json!({
            "server_id": server.id,
            "slug": body.slug,
            "server": server.slug,
            "driver": server.driver,
            "database": database,
            "username": username,
            "locale": body.locale,
            "owner_instance_id": owner_instance.as_ref().map(|(i, _)| i.id),
            "test_database": test_database,
            "test_processes": test_processes,
            "reserved": true,
        });
        let op = operations::record(&server.node, kind::CREATE, input).await?;
        let run = CreateRun {
            reserved: true,
            repair: false,
        };
        Ok((op, claim, run))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, {
        let node = server.node.clone();
        move |s| async move { create_job(s, node, body.slug, run).await }
    });
    Ok(accepted(op))
}

/// How long after a failed create the identical request retries it on the same record (Orbit's
/// `DatabaseExecutionIntent::RETRY_HOURS`).
const RETRY_HOURS: i64 = 24;

/// How one `database.create` run treats its record, from the Operation's input.
#[derive(Clone, Copy, Debug)]
struct CreateRun {
    /// This run reserved the record (a fresh create, not a retry or repair). A `database.name_conflict` then gives the
    /// record back: the agent refuses a foreign name before it changes anything.
    reserved: bool,
    /// The run repairs an active database's missing test pool databases. A failed repair leaves the database
    /// `active`: what was already there still serves.
    repair: bool,
}

/// The owner's password comes from the database's encrypted column and the server's admin password from the server's.
/// SQL creates provision the recorded database and its test pool. Valkey creates save the new ACL user.
///
/// A fresh create refused with `database.name_conflict` deletes its record (Orbit's `releases_reservation`), so a
/// foreign login or database never stays recorded as Orbit's. A failed repair fails its Operation and keeps the
/// database `active`.
async fn create_job(state: AppState, node: String, slug: String, run: CreateRun) -> JobResult {
    let d = load(&slug).await?;
    let (server, address, root_password) = server_admin(d.server_id).await?;
    let params = if d.driver == "redis" {
        json!({
            "driver": "redis",
            "server_slug": server.slug,
            "address": address,
            "port": server.port,
            "root_password": root_password.as_str(),
                "database": d.database,
            "username": d.username,
            "password": d.password.as_str(),
            "users": [{"username": d.username, "password": d.password.as_str(), "rules": d.acl_rules}],
        })
    } else {
        let databases = ddb::all_database_names(&d);
        let test_prefix = (d.driver == "mysql")
            .then_some(d.test_database.as_deref())
            .flatten();
        json!({
            "driver": d.driver,
            "address": address,
            "port": server.port,
            "root_password": root_password.as_str(),
            "database": d.database,
            "databases": databases,
            "username": d.username,
            "password": d.password.as_str(),
            "locale": d.locale,
            "test_prefix": test_prefix,
        })
    };
    let res = operations::send_action(&state, &node, action::DATABASE_CREATE, params).await;
    if let Err(err) = &res
        && run.reserved
        && err.code() == "database.name_conflict"
        && ddb::release_reserved(d.id).await.map_err(db_err)?
    {
        return res;
    }
    let status = if res.is_ok() || run.repair {
        "active"
    } else {
        "failed"
    };
    ddb::set_database_status(d.id, status, Utc::now())
        .await
        .map_err(db_err)?;
    if res.is_ok() {
        crate::extensions::database_credentials_changed(&[DatabaseCredentialTarget::Owner {
            connection_id: d.id,
        }])
        .await;
    }
    res
}

// ---- register existing database ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterBody {
    slug: String,
    server: String,
    database: String,
    username: String,
    password: String,
}

struct RegisterSpec {
    slug: String,
    server: String,
    database: String,
    username: String,
}

fn valid_database_name_for(driver: &str, name: &str) -> bool {
    let max = match driver {
        "pgsql" => PG_DATABASE_MAX_LENGTH,
        "mysql" => MYSQL_DATABASE_MAX_LENGTH,
        _ => return false,
    };
    (1..=max).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `POST /api/v1/database-connections/register`: records a database that already exists on an
/// active PostgreSQL or MySQL database server after proving ownership over TCP and refusing
/// foreign or elevated roles, without re-creating the database or changing its password.
async fn register(
    state: Inject<AppState>,
    crate::api::SecretJson(body): crate::api::SecretJson<RegisterBody>,
) -> ApiResult<Response> {
    if !valid_slug(&body.slug) {
        return Err(ApiError::validation(
            "slug",
            "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if !valid_username(&body.username) {
        return Err(ApiError::validation(
            "username",
            "username must be 1 to 32 letters, digits or _, not starting with a digit",
        ));
    }
    if body.password.is_empty()
        || body.password.len() > 1024
        || body.password.contains(['\0', '\r', '\n'])
    {
        return Err(ApiError::validation(
            "password",
            "password must be 1 to 1024 characters without NUL or line breaks",
        ));
    }
    let server = ddb::get_server(&body.server).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "database.server_missing",
            format!("database server {} not found", body.server),
        )
    })?;
    if !matches!(server.driver.as_str(), "pgsql" | "mysql") {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Registering an existing database requires a PostgreSQL or MySQL Database server.",
        ));
    }
    if !valid_database_name_for(&server.driver, &body.database) {
        return Err(ApiError::validation(
            "database",
            "database must be a plain identifier of letters, digits or _",
        ));
    }
    if system_database_for(&server.driver, &body.database) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.system_database",
            format!("{} is a system database", body.database),
        ));
    }
    if reserved_for(&server.driver, &body.username) {
        return Err(reserved_error(&body.username));
    }
    if server.driver == "pgsql" && !body.password.bytes().all(|c| (b' '..=b'~').contains(&c)) {
        return Err(ApiError::validation(
            "password",
            "A PostgreSQL password must contain printable ASCII characters.",
        ));
    }
    if server.status != "active" {
        return Err(ApiError::conflict(
            "database.server_inactive",
            format!("database server {} is {}", server.slug, server.status),
        ));
    }
    database_node(&state, &server.node).await?;
    // No record holds the password: only the Operation's task does, until the node registered the database.
    let password = body.password.clone();
    let (op, claim) = super::transaction(async || {
        let current = find_server(&server.slug).await?;
        if current.status != "active" {
            return Err(ApiError::conflict(
                "database.server_inactive",
                format!("database server {} is {}", current.slug, current.status),
            ));
        }
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        ddb::check_registration_free(
            server.id,
            &server.driver,
            &body.slug,
            &body.database,
            &body.username,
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
                    "server {} already records a database or login named {} or {}",
                    server.slug, body.database, body.username
                ),
            ),
        })?;
        let input = json!({
            "server_id": server.id,
            "slug": body.slug,
            "server": server.slug,
            "driver": server.driver,
            "database": body.database,
            "username": body.username,
        });
        let op = operations::record(&server.node, kind::REGISTER, input).await?;
        Ok((op, claim))
    })
    .await?;
    let spec = RegisterSpec {
        slug: body.slug,
        server: server.slug,
        database: body.database,
        username: body.username,
    };
    let node = server.node.clone();
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        register_job(s, password, node, spec).await
    });
    Ok(accepted(op))
}

async fn register_job(
    state: AppState,
    password: String,
    node: String,
    spec: RegisterSpec,
) -> JobResult {
    let server = ddb::get_server(&spec.server)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {} was removed", spec.server))?;
    let (server, address, root_password) = server_admin(server.id).await?;
    let params = json!({
        "driver": server.driver,
        "address": address,
        "port": server.port,
        "root_password": root_password.as_str(),
        "database": spec.database,
        "username": spec.username,
        "password": password,
    });
    let out = operations::send_action(&state, &node, action::DATABASE_REGISTER, params).await?;
    let locale = out["locale"].as_str();
    let connection_id = ddb::insert_registered_database(
        &NewDatabase {
            slug: &spec.slug,
            driver: &server.driver,
            server_id: server.id,
            database: &spec.database,
            locale,
            username: &spec.username,
            password: &password,
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .map_err(db_err)?
    .map_err(|taken| match taken {
        DatabaseTaken::Slug => operations::JobError::coded(
            "database.slug_conflict",
            format_args!("database {} already exists", spec.slug),
        ),
        DatabaseTaken::Name => operations::JobError::coded(
            "database.name_conflict",
            format_args!(
                "server {} already records {} or {}",
                server.slug, spec.database, spec.username
            ),
        ),
    })?;
    crate::extensions::database_credentials_changed(&[DatabaseCredentialTarget::Owner {
        connection_id,
    }])
    .await;
    Ok(out)
}

#[derive(Deserialize)]
struct DatabaseListQuery {
    server: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// The databases that the caller reaches: those on its own node and on the nodes that it has a grant to, or all of them with Hub access.
/// A server that it does not reach is none to it.
async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<DatabaseListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let nodes = access::reached_nodes(&state, &caller).await?;
    let server_id = match &q.server {
        Some(slug) => {
            let found = ddb::reached_server(slug, nodes.as_deref()).await?;
            Some(found.ok_or_else(|| no_server(slug))?)
        }
        None => None,
    };
    let (nodes, after) = (nodes.as_deref(), after.as_deref());
    let mut items = ddb::list_reached_databases(server_id, nodes, after, limit + 1).await?;
    let next = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|d| encode_cursor(&d.slug))
    } else {
        None
    };
    let mut views = Vec::with_capacity(items.len());
    for d in items {
        let server = ddb::get_server_by_id(d.server_id).await?;
        let size = measured::size(&state, server.as_ref(), &d);
        let mut row = view_on(d, server.as_ref()).await?;
        if let Some(row) = row.as_object_mut() {
            // No answer with measurements names a login. `database:show` and `database:user:list` do.
            row.retain(|field, _| !["username", "users"].contains(&field.as_str()));
            row.insert("size".into(), json!(size));
        }
        views.push(row);
    }
    let items = views;
    Ok(page(items, next))
}

async fn show(Path(slug): Path<String>) -> ApiResult {
    let d = find(&slug).await?;
    Ok(data(view(d).await?))
}

/// The fields `database:update` takes (the PHP Orbit's `DatabaseConnectionFieldRules::updateKeys`, for what an Orbit
/// connection holds: `node` names the server's node).
const UPDATE_FIELDS: [&str; 6] = ["driver", "node", "port", "database", "username", "password"];

/// Managed connection settings are immutable. Valid requests receive the managed connection error.
async fn update(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    crate::api::SecretJson(body): crate::api::SecretJson<Value>,
) -> ApiResult<Response> {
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
    if matches!(d.status.as_str(), "pending" | "removing") || import::busy(&state, &d) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is changing", d.slug),
        ));
    }
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    ensure_no_running_server_op(server.id).await?;
    Err(ApiError::conflict(
        "database.server_connection_managed",
        "Managed connection settings are fixed.",
    ))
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
    if matches!(d.status.as_str(), "pending" | "removing") || import::busy(state, d) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is {}", d.slug, d.status),
        ));
    }
    let server = ddb::get_server_by_id(d.server_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
    ensure_no_running_server_op(server.id).await?;
    database_node(state, &server.node).await?;
    Ok(server)
}

async fn destroy(state: Inject<AppState>, Path(slug): Path<String>) -> ApiResult<Response> {
    let (op, claim, d) = super::transaction(async || {
        let d = find(&slug).await?;
        let attached = ddb::instance_attachments(d.id).await?;
        if attached > 0 {
            return Err(ApiError::conflict(
                "database.connection_attached",
                format!("database {slug} is attached to an Instance; detach it first"),
            ));
        }
        if ddb::active_test_lease_count(d.id, Utc::now()).await? > 0 {
            return Err(ApiError::conflict(
                "database.test_pool_leased",
                format!(
                    "database {slug} has active test database leases; release or clean them up first"
                ),
            ));
        }
        let server = settled(&state, &d).await?;
        let claim = state.locks.try_claim([
            Key::new(ResourceKind::DatabaseServer, server.id.to_string()),
            Key::new(ResourceKind::DatabaseConnection, d.slug.as_str()),
        ]).map_err(|busy| {
            let message = if busy.0 == ResourceKind::DatabaseConnection {
                "An Instance attachment is in progress for this database."
            } else {
                "Another Operation owns this target."
            };
            ApiError::conflict("operation.target_busy", message)
        })?;
        // An attach that still runs is busy, above. This one is over and may have left the database in use.
        let left = crate::db::held_paths::Attached::Database(d.id);
        if let Some(instance) = crate::db::held_paths::left_in(left).await?.first() {
            return Err(ApiError::conflict(
                "database.connection_attached",
                format!(
                    "a failed attach may have left database {slug} in the .env of Instance {instance}; detach it there first"
                ),
            ));
        }
        let logins = logins(&d).await?;
        ddb::set_database_status(d.id, "removing", Utc::now()).await?;
        let input = json!({
            "server_id": server.id,
            "slug": d.slug,
            "server": server.slug,
            "database": d.database,
            "databases": ddb::all_database_names(&d),
            "users": logins,
        });
        let op = operations::record(&server.node, kind::DESTROY, input).await?;
        Ok((op, claim, d))
    })
    .await?;
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        let result = destroy_job(&s, &d).await;
        if result.is_err() {
            // The node may already have removed the database. Keep it unavailable until destroy is retried.
            ddb::set_database_status(d.id, "failed", Utc::now())
                .await
                .map_err(db_err)?;
        }
        result
    });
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

/// Drops the database and deletes its record. Shared owners stay on the server.
async fn destroy_job(state: &AppState, d: &Database) -> JobResult {
    let (server, address, root_password) = server_admin(d.server_id).await?;
    let mut targets = vec![DatabaseCredentialTarget::Owner {
        connection_id: d.id,
    }];
    let params = if d.driver == "redis" {
        json!({
            "driver": "redis",
            "server_slug": server.slug,
            "address": address,
            "port": server.port,
            "root_password": root_password.as_str(),
            "owner": d.username,
        })
    } else {
        let logins = ddb::list_users(d.id).await.map_err(db_err)?;
        let drop_users: Vec<Value> = logins
            .iter()
            .map(|u| json!({"name": u.username, "replication": u.replication}))
            .collect();
        targets.extend(logins.into_iter().map(|u| DatabaseCredentialTarget::User {
            connection_id: d.id,
            username: u.username,
        }));
        let owner_shared = ddb::owner_shared_elsewhere(server.id, d.id, &d.username)
            .await
            .map_err(db_err)?;
        let databases = ddb::all_database_names(d);
        let test_prefix = (d.driver == "mysql")
            .then_some(d.test_database.as_deref())
            .flatten();
        json!({
            "driver": d.driver,
            "address": address,
            "port": server.port,
            "root_password": root_password.as_str(),
            "database": d.database,
            "databases": databases,
            "owner": d.username,
            "drop_owner": !owner_shared,
            "test_prefix": test_prefix,
            "users": drop_users,
        })
    };
    let result =
        operations::send_action(state, &server.node, action::DATABASE_DESTROY, params).await?;
    ddb::delete_database(d.id).await.map_err(db_err)?;
    crate::extensions::database_credentials_changed(&targets).await;
    Ok(result)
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
    Ok(())
}

async fn user_create(
    state: Inject<AppState>,
    Path(slug): Path<String>,
    crate::api::SecretJson(body): crate::api::SecretJson<UserBody>,
) -> ApiResult<Response> {
    validate_user(&body)?;
    let d = find(&slug).await?;
    if !matches!(d.driver.as_str(), "pgsql" | "mysql") {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Database users require a PostgreSQL or MySQL Database server.",
        ));
    }
    if d.driver == "mysql" && body.replication {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "database.driver_unsupported",
            "Replication users require a PostgreSQL Database server.",
        ));
    }
    if reserved_for(&d.driver, &body.username) {
        return Err(reserved_error(&body.username));
    }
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
    let read_only = body.read_only();
    // No record holds the password until the node made the login: only the Operation's task does.
    let password = body.password.clone();
    let (op, claim) = super::transaction(async || {
        let d = find(&slug).await?;
        if d.status != "active" || import::busy(&state, &d) {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("database {slug} is {}", d.status),
            ));
        }
        let claim = claim_server(&state, server.id)?;
        ensure_no_running_server_op(server.id).await?;
        // The login is this connection's from admission on, before the node may make or alter it: a second
        // connection on the server gets a conflict instead of the same engine login.
        if ddb::username_elsewhere(server.id, d.id, &body.username).await?
            || !ddb::reserve_username(server.id, d.id, &body.username, Utc::now()).await?
        {
            return Err(ApiError::conflict(
                "database.name_conflict",
                format!(
                    "login {} belongs to another database or is this database's owner",
                    body.username
                ),
            ));
        }
        let input = json!({
            "server_id": server.id,
            "database": slug,
            "username": body.username,
            "read_only": read_only,
            "replication": body.replication,
        });
        let op = operations::record(&server.node, kind::USER_CREATE, input).await?;
        Ok((op, claim))
    })
    .await?;
    let user = NewUser {
        username: body.username,
        read_only,
        replication: body.replication,
    };
    let node = server.node.clone();
    operations::run_held(&state, op.clone(), claim, move |s| async move {
        user_create_job(s, password, node, slug, user).await
    });
    Ok(accepted(op))
}

/// Node error codes of `database_user.create` that it answers before it creates or alters any login.
const USER_CREATE_MADE_NOTHING: &[&str] = &[
    "database.driver_unsupported",
    "database.user_reserved",
    "database.wal_level_not_logical",
];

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
    password: String,
    node: String,
    slug: String,
    user: NewUser,
) -> JobResult {
    let d = load(&slug).await?;
    let (server, address, root_password) = server_admin(d.server_id).await?;
    let recorded = ddb::list_users(d.id)
        .await
        .map_err(db_err)?
        .into_iter()
        .find(|u| u.username == user.username);
    let params = json!({
        "driver": d.driver,
        "address": address,
        "port": server.port,
        "root_password": root_password.as_str(),
        "database": d.database,
        "owner": d.username,
        "username": user.username,
        "password": password,
        "read_only": user.read_only,
        "replication": user.replication,
        "recorded_read_only": recorded.as_ref().map(|u| u.read_only),
    });
    // Never alter an engine login another connection reserved. A reservation lost since admission (none recorded) is
    // taken again only while it is free.
    if !ddb::reserve_username(d.server_id, d.id, &user.username, Utc::now())
        .await
        .map_err(db_err)?
    {
        return Err(operations::JobError::coded(
            "database.name_conflict",
            format_args!("login {} is reserved by another database", user.username),
        ));
    }
    let out =
        match operations::send_action(&state, &node, action::DATABASE_USER_CREATE, params).await {
            Ok(out) => out,
            Err(err) => {
                // Only a refusal before the node touched any login gives the reservation back. An unknown answer
                // (timeout, lost reply, restart, a failure after the role changed) keeps it.
                if USER_CREATE_MADE_NOTHING.contains(&err.code()) {
                    ddb::release_username(d.server_id, d.id, &user.username)
                        .await
                        .map_err(db_err)?;
                }
                return Err(err);
            }
        };
    let user = User {
        username: user.username,
        password: crate::db::encrypt(password).await.map_err(db_err)?,
        read_only: user.read_only,
        replication: user.replication,
        created_at: Utc::now(),
    };
    ddb::upsert_user(d.id, &user).await.map_err(db_err)?;
    crate::extensions::database_credentials_changed(&[DatabaseCredentialTarget::User {
        connection_id: d.id,
        username: user.username,
    }])
    .await;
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
    pub(super) use orbit_hub_test_support::databases::active_agent_pg_server;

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

    /// Every MySQL worker database of an Instance-owned pool has a grant target (each `_`
    /// escaped) of at most 64 bytes, for any slug and any worker count.
    #[test]
    fn mysql_worker_grant_targets_fit_64_bytes() {
        let escaped = |name: &str| name.len() + name.matches('_').count();
        for slug in [
            "shop",
            &"a".repeat(64),
            &"a_".repeat(32),
            &"ab-".repeat(21),
            "abcdefghij-abcdefghij-abcdefghij-abcdefghij-abcdefghij-abcdefghi",
        ] {
            let database = managed_name(slug, MYSQL_DATABASE_MAX_LENGTH, true);
            let test = mysql_test_database(&database);
            for n in 1..=pool::MAX_PROCESSES {
                let worker = format!("{test}_test_{n}");
                assert!(escaped(&worker) <= 64, "{slug}: {worker}");
            }
        }
    }

    /// Every database Operation kind that changes a server holds its fence. A read does not, and
    /// and rejected connection updates never record an Operation.
    #[test]
    fn every_server_operation_kind_is_fenced() {
        let every = [
            kind::SERVER_CREATE,
            kind::CREATE,
            kind::REGISTER,
            kind::DESTROY,
            kind::USER_CREATE,
            kind::SERVER_DESTROY,
            kind::SERVER_RESTART,
            kind::SERVER_TRANSFER,
            kind::WRITE,
            kind::IMPORT,
            kind::TEST_POOL_RELEASE,
            kind::TEST_POOL_CLEANUP,
        ];
        let mut fenced = kind::SERVER_FENCED.to_vec();
        fenced.sort_unstable();
        let mut expected = every.to_vec();
        expected.sort_unstable();
        assert_eq!(fenced, expected);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_running_server_operation_of_each_fenced_kind_is_seen() {
        orbit_hub_test_support::databases::active_database().await;
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        for k in kind::SERVER_FENCED {
            assert!(
                !ddb::has_running_server_operation(server.id, kind::SERVER_FENCED)
                    .await
                    .unwrap()
            );
            operations::record("db", k, json!({"server_id": server.id}))
                .await
                .unwrap();
            assert!(
                ddb::has_running_server_operation(server.id, kind::SERVER_FENCED)
                    .await
                    .unwrap(),
                "{k}"
            );
            assert!(ensure_no_running_server_op(server.id).await.is_err(), "{k}");
            db::sql("UPDATE operations SET status = 'succeeded'")
                .unwrap()
                .update()
                .await
                .unwrap();
        }
    }

    async fn database_node_record(online: bool) {
        db::insert_node("db", "10.0.0.7", &["database".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("db", "database", "active", Utc::now())
            .await
            .unwrap();
        if online {
            crate::presence::test_heartbeat("db", Utc::now())
                .await
                .unwrap();
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_server_publishes_only_on_private_lan_hosts(app: Application) {
        let s = state(&app).await;
        database_node_record(true).await;
        let (status, reply) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": "pg", "node": "db"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let server = ddb::get_server("pg").await.unwrap().unwrap();
        for (ip, expected) in [
            ("203.0.113.1", None),
            ("192.168.6.10", Some("192.168.6.10")),
        ] {
            // Cluster routing may already have recorded a unicast address outside private ranges.
            db::node_settings::set_lan_ip("db", Some(ip.parse().unwrap()))
                .await
                .unwrap();
            let params = server_create_params(&server, "10.0.0.7", "unused")
                .await
                .unwrap();
            assert_eq!(params.get("lan_address").and_then(Value::as_str), expected);
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn server_create_validates_and_needs_a_database_node(app: Application) {
        let s = state(&app).await;
        for body in [
            json!({"slug": "Pg", "node": "db"}),
            json!({"slug": "pg", "node": "db", "driver": "oracle"}),
            json!({"slug": "pg", "node": "db", "tag": "17"}),
            json!({"slug": "pg", "node": "db", "driver": "mysql", "tag": "8.0"}),
            json!({"slug": "pg", "node": "db", "driver": "redis", "tag": "7.2"}),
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
        crate::presence::test_heartbeat("db", Utc::now())
            .await
            .unwrap();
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
        // The Hub keeps the admin password encrypted; no Operation holds it.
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
            crate::presence::test_seen(node, "0.1.0", Utc::now())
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
                acl_rules: None,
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
        // The server is fenced until that Operation ends; a create before then is `operation.target_busy`.
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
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
                acl_rules: None,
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
    async fn managed_connection_updates_return_conflict(app: Application) {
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
                acl_rules: None,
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
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.server_connection_managed");
        assert!(!res.to_string().contains("stored-secret"));
        let operations: Option<i64> = crate::db::sql("SELECT count(*) FROM operations")
            .unwrap()
            .scalar()
            .await
            .unwrap();
        assert_eq!(operations, Some(0));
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
                acl_rules: None,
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

    #[laravel::test(app = crate::app::testing)]
    async fn connection_and_server_lists_show_their_records_and_no_password(app: Application) {
        let s = state(&app).await;
        let agent = crate::bus::fake::Agent::new(|kind, _| panic!("unexpected order {kind}"));
        let server = active_agent_pg_server(&agent).await;
        let id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: server,
                database: "shop_main",
                locale: None,
                username: "shop_owner",
                password: "shop-secret",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(id, "active", Utc::now())
            .await
            .unwrap();

        let (status, connections) =
            call(&s, Method::GET, "/api/v1/database-connections", None).await;
        assert_eq!(status, StatusCode::OK, "{connections}");
        assert_eq!(connections["data"].as_array().unwrap().len(), 1);
        let connection = &connections["data"][0];
        for (field, expected) in [
            ("id", json!(id)),
            ("slug", json!("shop")),
            ("driver", json!("pgsql")),
            ("server", json!("pg")),
            ("node", json!("db")),
            ("database", json!("shop_main")),
            // The list names no login.
            ("username", Value::Null),
            ("users", Value::Null),
            ("status", json!("active")),
            ("has_password", json!(true)),
            ("users_count", json!(0)),
        ] {
            assert_eq!(connection[field], expected, "{field}: {connection}");
        }

        let (status, servers) = call(&s, Method::GET, "/api/v1/database-servers", None).await;
        assert_eq!(status, StatusCode::OK, "{servers}");
        assert_eq!(servers["data"].as_array().unwrap().len(), 1);
        let listed = &servers["data"][0];
        for (field, expected) in [
            ("slug", json!("pg")),
            ("driver", json!("pgsql")),
            ("node", json!("db")),
            ("tag", json!("18")),
            ("port", json!(5432)),
            ("address", json!("10.0.0.5")),
            ("bridge_address", json!("10.253.0.1")),
            ("databases_count", json!(1)),
            ("status", json!("active")),
        ] {
            assert_eq!(listed[field], expected, "{field}: {listed}");
        }

        for (record, list) in [(connection, &connections), (listed, &servers)] {
            for field in ["password", "admin_password", "root_password"] {
                assert!(record.get(field).is_none(), "{field}: {record}");
            }
            for secret in ["shop-secret", "pg-admin-secret"] {
                assert!(!list.to_string().contains(secret), "{list}");
            }
        }
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_connection_without_a_test_pool_refuses_show_and_lease(app: Application) {
        let s = state(&app).await;
        orbit_hub_test_support::databases::active_database().await;
        let pool = "/api/v1/database-connections/shop/test-pool";
        let lease = format!("{pool}/lease");
        for (method, uri, body, want, code) in [
            (
                Method::GET,
                pool,
                None,
                StatusCode::CONFLICT,
                "database.test_pool_missing",
            ),
            (
                Method::POST,
                lease.as_str(),
                Some(json!({"ttl_seconds": 5})),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            (
                Method::POST,
                lease.as_str(),
                Some(json!({})),
                StatusCode::CONFLICT,
                "database.test_pool_missing",
            ),
        ] {
            let (status, res) = call(&s, method, uri, body).await;
            assert_eq!(status, want, "{uri}: {res}");
            assert_eq!(res["error"]["code"], code, "{uri}");
        }
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn mysql_and_valkey_servers_coexist_and_follow_engine_rules(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let now = Utc::now();
        db::insert_node("db", "10.0.0.7", &["database".into()], now)
            .await
            .unwrap();
        db::set_role("db", "database", "active", now).await.unwrap();
        crate::presence::test_seen("db", "0.1.0", now)
            .await
            .unwrap();
        db::record_seal_key("db", &agent.seal_key("db"))
            .await
            .unwrap();

        // Create PostgreSQL, MySQL and Valkey servers on the same node on default ports.
        for (slug, driver, tag, port) in [
            ("pg", "pgsql", "18", 5432),
            ("my", "mysql", "8.4", 3306),
            ("vk", "redis", "8.1", 6379),
        ] {
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/database-servers",
                Some(json!({"slug": slug, "node": "db", "driver": driver})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{slug}: {res}");
            assert_eq!(res["data"]["input"]["driver"], driver);
            assert_eq!(res["data"]["input"]["tag"], tag);
            assert_eq!(res["data"]["input"]["port"], port);
            crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        }

        // Another server on the same node and port is refused with database.server_port_in_use.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": "my2", "node": "db", "driver": "mysql", "port": 3306})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.server_port_in_use");

        // Mark MySQL and Valkey active.
        for slug in ["my", "vk"] {
            let srv = ddb::get_server(slug).await.unwrap().unwrap();
            ddb::set_server_active(srv.id, "10.0.0.7", None, Utc::now())
                .await
                .unwrap();
        }

        // MySQL database create: refuses locale and system databases; accepts valid slug and escapes grants.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop", "server": "my", "locale": "C.UTF-8"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "mysql", "server": "my"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.system_database");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "orders-app", "server": "my"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["driver"], "mysql");
        assert_eq!(res["data"]["input"]["database"], "orders_app");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        let my_db = ddb::get_database("orders-app").await.unwrap().unwrap();
        ddb::set_database_status(my_db.id, "active", Utc::now())
            .await
            .unwrap();

        // MySQL user create: refuses replication, reserved names, accepts non-ASCII password without NUL/newlines.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/orders-app/users",
            Some(json!({"username": "repl", "password": "pw", "replication": true})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/orders-app/users",
            Some(json!({"username": "root", "password": "pw"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.user_reserved");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/orders-app/users",
            Some(json!({"username": "reader", "password": "pässword", "read_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database_user.create");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;

        // Valkey database create: requires patterns and allow, refuses default/invalid rules, builds ACL rules.
        for bad in [
            json!({"slug": "cache", "server": "vk"}),
            json!({"slug": "cache", "server": "vk", "patterns": ["*"], "allow": ["@read"]}),
            json!({"slug": "cache", "server": "vk", "patterns": ["app:*"], "allow": ["@all"]}),
            json!({"slug": "cache", "server": "vk", "patterns": ["app:*"], "allow": ["@scripting"]}),
            json!({"slug": "cache", "server": "vk", "patterns": ["app:*"], "allow": ["@read"], "database": 1000}),
        ] {
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/database-connections",
                Some(bad.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {res}");
        }
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "default", "server": "vk", "patterns": ["app:*"], "allow": ["@read"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.user_reserved");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "app-cache",
                "server": "vk",
                "patterns": ["app:*"],
                "allow": ["@read", "@write", "ping"],
                "database": 2
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["driver"], "redis");
        assert_eq!(res["data"]["input"]["database"], "2");
        assert_eq!(res["data"]["input"]["username"], "app-cache");
        crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        let vk_db = ddb::get_database("app-cache").await.unwrap().unwrap();
        assert_eq!(
            vk_db.acl_rules.as_deref(),
            Some(
                "on ~app:* resetchannels -@all +@read +@write +ping -@admin -@dangerous -function -script"
            )
        );
        ddb::set_database_status(vk_db.id, "active", Utc::now())
            .await
            .unwrap();

        // Extra users on Valkey are refused.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/app-cache/users",
            Some(json!({"username": "reader", "password": "pw"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        // Confirming password authentication needs neither a Hub Operation nor an agent order.
        let operations_before = crate::api::tests::operation_count().await;
        let (status, res) = call(
            &s,
            Method::PATCH,
            "/api/v1/database-servers/vk",
            Some(json!({"require_password": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["slug"], "vk");
        assert_eq!(res["data"]["default_open"], false);
        assert_eq!(
            crate::api::tests::operation_count().await,
            operations_before
        );
    }

    fn ok_db_agent_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                Ok(match kind {
                    action::DATABASE_REGISTER => {
                        if params["username"] == "bad_owner" {
                            return Err(orbit_proto::ActionError::coded(
                                "database.role_elevated",
                                "role bad_owner holds elevated privileges",
                            ));
                        }
                        json!({
                            "database": params["database"],
                            "username": params["username"],
                            "registered": true
                        })
                    }
                    action::DATABASE_USER_CREATE if params["password"] == "no-wal" => {
                        return Err(orbit_proto::ActionError::coded(
                            "database.wal_level_not_logical",
                            "replication needs wal_level=logical",
                        ));
                    }
                    action::DATABASE_USER_CREATE if params["password"] == "fail-once" => {
                        return Err(orbit_proto::ActionError::coded(
                            "database.query_failed",
                            "interrupted before unlock",
                        ));
                    }
                    action::DATABASE_TEST_CLEAN => json!({"cleaned": params["databases"]}),
                    _ => json!({}),
                })
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// Reads answer synchronously with no Operation and never hold the server; a read is refused
    /// only while a server Operation runs (Orbit's per-read `database_read:<id>` fence).
    #[laravel::test(app = ok_db_agent_app)]
    async fn reads_run_side_by_side_and_refuse_only_while_a_server_operation_runs(
        app: Application,
    ) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let pg = active_agent_pg_server(&agent).await;
        let id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: pg,
                database: "shop",
                locale: None,
                username: "shop",
                password: "shop-secret",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(id, "active", Utc::now())
            .await
            .unwrap();
        let read = || {
            call(
                &s,
                Method::POST,
                "/api/v1/database-connections/shop/query",
                Some(json!({"sql": "SELECT 1"})),
            )
        };
        let tables = || {
            call(
                &s,
                Method::GET,
                "/api/v1/database-connections/shop/tables",
                None,
            )
        };

        // Reads answer at once and start no Operation.
        let before = crate::api::tests::operation_count().await;
        for (status, res) in [read().await, read().await, tables().await] {
            assert_eq!(status, StatusCode::OK, "{res}");
        }
        assert_eq!(crate::api::tests::operation_count().await, before);
        // A write holds the server fence; while it runs, reads and tables are refused.
        agent.hold(true);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop/query",
            Some(json!({"sql": "DELETE FROM t", "write": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let write_op = res["data"]["id"].as_str().unwrap().to_owned();
        for (status, res) in [read().await, tables().await] {
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");
        }
        s.bus.release_held();
        assert_eq!(
            crate::api::tests::finished(&s, &write_op).await["status"],
            "succeeded"
        );

        // A running create refuses reads and tables on its server.
        agent.hold(true);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-two", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let create_op = res["data"]["id"].as_str().unwrap().to_owned();
        for (status, res) in [read().await, tables().await] {
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "operation.target_busy");
        }
        s.bus.release_held();
        assert_eq!(
            crate::api::tests::finished(&s, &create_op).await["status"],
            "succeeded"
        );
        let (status, res) = read().await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn register_existing_database_validates_and_records_active_connection(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg_server = active_agent_pg_server(&agent).await;
        let vk_server = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(vk_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();

        // Missing server -> 404 database.server_missing.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "existing-app",
                "server": "no-such-srv",
                "database": "existing_app",
                "username": "existing_user",
                "password": "owner-password-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
        assert_eq!(res["error"]["code"], "database.server_missing");

        // Valkey server -> 422 database.driver_unsupported.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "existing-vk",
                "server": "vk",
                "database": "0",
                "username": "existing_user",
                "password": "owner-password-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        // System database & reserved login refused.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "sys-db",
                "server": "pg",
                "database": "postgres",
                "username": "app_owner",
                "password": "owner-password-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "database.system_database");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "res-user",
                "server": "pg",
                "database": "existing_app",
                "username": "postgres",
                "password": "owner-password-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "database.user_reserved");

        // Register succeeds when agent verifies ownership; password stays out of op.input.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "existing-app",
                "server": "pg",
                "database": "existing_app",
                "username": "existing_user",
                "password": "existing-owner-secret"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "database.register");
        assert!(res["data"]["input"].get("password").is_none());
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, action::DATABASE_REGISTER);
        assert_eq!(runs[0].params["database"], "existing_app");
        assert_eq!(runs[0].params["username"], "existing_user");
        assert_eq!(runs[0].params["password"], "existing-owner-secret");
        assert_eq!(runs[0].params["root_password"], "pg-admin-secret");

        let rec = ddb::get_database("existing-app").await.unwrap().unwrap();
        assert_eq!(rec.status, "active");
        assert_eq!(rec.database, "existing_app");
        assert_eq!(rec.username, "existing_user");
        assert_eq!(rec.password.as_str(), "existing-owner-secret");
        crate::api::tests::assert_operations_hold_none_of(&[
            "existing-owner-secret",
            "pg-admin-secret",
        ])
        .await;

        // Re-registering same slug or database name is refused with 409.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "existing-app",
                "server": "pg",
                "database": "other_db",
                "username": "other_user",
                "password": "pw"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.slug_conflict");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "existing-app-2",
                "server": "pg",
                "database": "existing_app",
                "username": "other_user",
                "password": "pw"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.name_conflict");

        // Failed agent verification leaves no database_connections row behind.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/register",
            Some(json!({
                "slug": "elevated-app",
                "server": "pg",
                "database": "elevated_db",
                "username": "bad_owner",
                "password": "elevated-secret"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(ddb::get_database("elevated-app").await.unwrap().is_none());
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn instance_owned_database_test_pool_lifecycle_and_shared_owner(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg_server = active_agent_pg_server(&agent).await;

        let vk_server = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::set_server_active(vk_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();

        // Create an active Instance on node `db` so bridge address resolves.
        let inst_id =
            orbit_hub_test_support::instance_on("db", "shop", "laravel-app", "active").await;

        // Valkey refuses instance_id.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "vk-inst",
                "server": "vk",
                "instance_id": inst_id,
                "patterns": ["app:*"],
                "allow": ["@read"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(res["error"]["code"], "database.driver_unsupported");

        // Create Instance-owned PG DB #1 with 2 test pool slots.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "shop-main",
                "server": "pg",
                "instance_id": inst_id,
                "test_processes": 2
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let db1 = ddb::get_database("shop-main").await.unwrap().unwrap();
        assert_eq!(db1.owner_instance_id, Some(inst_id));
        assert_eq!(db1.test_database.as_deref(), Some("shop_main_test"));
        assert_eq!(db1.test_processes, Some(2));
        assert_eq!(db1.username, "shop_default");
        let create1 = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::DATABASE_CREATE)
            .unwrap();
        assert_eq!(
            create1.params["databases"],
            json!([
                "shop_main",
                "shop_main_test",
                "shop_main_test_test_1",
                "shop_main_test_test_2"
            ])
        );

        // PG pool repair retry on active Instance-owned DB succeeds instead of 409 slug_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "shop-main",
                "server": "pg",
                "instance_id": inst_id,
                "test_processes": 2
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // Second Instance-owned PG DB for the SAME Instance reuses the shared owner & password.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "shop-billing",
                "server": "pg",
                "instance_id": inst_id,
                "test_processes": 1
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let db2 = ddb::get_database("shop-billing").await.unwrap().unwrap();
        assert_eq!(db2.username, db1.username);
        assert_eq!(db2.password.as_str(), db1.password.as_str());
        // Inspect pool, lease slots 1 & 2, verify bridge DB_HOST, no password, and 3rd lease -> 409 exhausted.
        let (status, pool_view) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop-main/test-pool",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pool_view}");
        assert_eq!(pool_view["data"]["total_slots"], 2);
        assert_eq!(pool_view["data"]["free_slots"], 2);
        assert_eq!(pool_view["data"]["active_leases"], 0);

        let (status, lease1) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-main/test-pool/lease",
            Some(json!({"holder": "pest-worker-1", "ttl_seconds": 300})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{lease1}");
        assert_eq!(lease1["data"]["slot"], 1);
        assert_eq!(lease1["data"]["database"], "shop_main_test_test_1");
        assert_eq!(lease1["data"]["env"]["DB_HOST"], "10.253.0.1");
        assert!(lease1["data"]["env"].get("DB_PASSWORD").is_none());
        let lease1_id = lease1["data"]["id"].as_i64().unwrap();

        let (status, lease2) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-main/test-pool/lease",
            Some(json!({"holder": "pest-worker-2", "ttl_seconds": 300})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{lease2}");
        assert_eq!(lease2["data"]["slot"], 2);
        let lease2_id = lease2["data"]["id"].as_i64().unwrap();

        let (status, exhausted) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-main/test-pool/lease",
            Some(json!({"holder": "pest-worker-3"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{exhausted}");
        assert_eq!(exhausted["error"]["code"], "database.test_pool_exhausted");

        // A connection a destroy marked `removing` leases nothing.
        ddb::set_database_status(db1.id, "removing", Utc::now())
            .await
            .unwrap();
        let (status, removing) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-main/test-pool/lease",
            Some(json!({"holder": "pest-worker-4"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{removing}");
        assert_eq!(removing["error"]["code"], "database.connection_inactive");
        ddb::set_database_status(db1.id, "active", Utc::now())
            .await
            .unwrap();

        // Destroying while leased is refused with 409 database.test_pool_leased.
        let (status, refused) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-main",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["error"]["code"], "database.test_pool_leased");

        // Release lease 1 -> cleans slot 1 and returns it to pool.
        let (status, rel) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/database-connections/shop-main/test-pool/leases/{lease1_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{rel}");
        assert_eq!(rel["data"]["kind"], "database.test_pool_release");
        let done = crate::api::tests::finished(&s, rel["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // Expire lease 2 in SQLite: slot 2 stays reserved (not silently reused) until cleanup runs!
        db::sql("UPDATE database_test_leases SET expires_at = ?1 WHERE id = ?2")
            .unwrap()
            .bind("2020-01-01T00:00:00+00:00")
            .bind(lease2_id)
            .update()
            .await
            .unwrap();
        let (status, pool_after_exp) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop-main/test-pool",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pool_after_exp}");
        assert_eq!(pool_after_exp["data"]["free_slots"], 1);
        assert_eq!(pool_after_exp["data"]["expired_leases"], 1);

        // Cleanup reclaims expired slot 2 via database.test_clean.
        let (status, cln) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/shop-main/test-pool/cleanup",
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{cln}");
        assert_eq!(cln["data"]["kind"], "database.test_pool_cleanup");
        let done = crate::api::tests::finished(&s, cln["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["reclaimed"], 1);
        assert_eq!(done["result"]["cleaned"], json!(["shop_main_test_test_2"]));
        let (status, cleaned) = call(
            &s,
            Method::GET,
            "/api/v1/database-connections/shop-main/test-pool",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cleaned}");
        assert_eq!(cleaned["data"]["active_leases"], 0);
        assert_eq!(cleaned["data"]["expired_leases"], 0);
        assert_eq!(cleaned["data"]["free_slots"], 2);
        assert_eq!(cleaned["data"]["leases"], json!([]));

        // Destroy shop-main: shared owner stays (drop_owner=false) because shop-billing still uses it.
        let (status, del1) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-main",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{del1}");
        let done = crate::api::tests::finished(&s, del1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let destroy1 = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::DATABASE_DESTROY)
            .unwrap();
        assert_eq!(destroy1.params["drop_owner"], false);
        assert_eq!(
            destroy1.params["databases"],
            json!([
                "shop_main",
                "shop_main_test",
                "shop_main_test_test_1",
                "shop_main_test_test_2"
            ])
        );

        // Destroy shop-billing: last DB for that shared owner -> drop_owner=true.
        let (status, del2) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-billing",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{del2}");
        let done = crate::api::tests::finished(&s, del2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let destroy2 = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::DATABASE_DESTROY)
            .unwrap();
        assert_eq!(destroy2.params["drop_owner"], true);
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn valkey_destroy_sends_only_the_owner_to_delete(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg_server = active_agent_pg_server(&agent).await;

        let vk_server = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(vk_server, "vk-root-secret")
            .await
            .unwrap();
        ddb::set_server_active(vk_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();

        for slug in ["vk-keep", "vk-drop"] {
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/database-connections",
                Some(json!({
                    "slug": slug,
                    "server": "vk",
                    "patterns": [format!("{slug}:*")],
                    "allow": ["@read", "@write"]
                })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }

        let (status, del) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/vk-drop",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{del}");
        let done = crate::api::tests::finished(&s, del["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let destroy = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::DATABASE_DESTROY)
            .unwrap();
        assert_eq!(destroy.params["driver"], "redis");
        assert_eq!(destroy.params["server_slug"], "vk");
        assert_eq!(destroy.params["owner"], "vk-drop");
        assert!(destroy.params.get("username").is_none());
        assert!(destroy.params.get("users").is_none());
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn failed_server_retry_refuses_changing_driver_or_port(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg = active_agent_pg_server(&agent).await;

        let failed_id = ddb::upsert_server("retry-pg", "pgsql", "db", "18", 5433, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(failed_id, "retry-pw").await.unwrap();
        ddb::set_server_status(failed_id, "failed", None, Utc::now())
            .await
            .unwrap();

        // Changing driver on a failed retry -> 409 database.server_slug_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": "retry-pg", "node": "db", "driver": "mysql", "port": 5433})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.server_slug_conflict");

        // Changing port on a failed retry -> 409 database.server_slug_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": "retry-pg", "node": "db", "driver": "pgsql", "port": 5434})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.server_slug_conflict");

        // Identical node, driver, tag and port retries cleanly.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": "retry-pg", "node": "db", "driver": "pgsql", "port": 5433})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }

    /// A login a user create reserved belongs to its database from admission on: another database on the same server
    /// cannot create or alter it, also while the first create's answer is unknown. Only an answer that made nothing gives
    /// it back.
    #[laravel::test(app = ok_db_agent_app)]
    async fn a_user_login_stays_with_the_database_that_reserved_it(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg = active_agent_pg_server(&agent).await;
        let server = ddb::upsert_server("my", "mysql", "db", "8.4", 3306, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(server, "my-root-pw").await.unwrap();
        ddb::set_server_active(server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let mut ids = Vec::new();
        for slug in ["one", "two"] {
            let id = ddb::insert_database(
                &ddb::NewDatabase {
                    slug,
                    driver: "mysql",
                    server_id: server,
                    database: slug,
                    locale: None,
                    username: slug,
                    password: "owner-pw",
                    acl_rules: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(id, "active", Utc::now())
                .await
                .unwrap();
            ids.push(id);
        }
        let (one, two) = (ids[0], ids[1]);
        let create = async |slug: &str, username: &str, password: &str| {
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/database-connections/{slug}/users"),
                Some(json!({"username": username, "password": password})),
            )
            .await;
            if status != StatusCode::ACCEPTED {
                return (status, res);
            }
            let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
            (status, done)
        };
        let sent = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::DATABASE_USER_CREATE)
                .count()
        };

        // The node's answer leaves it unknown whether the login changed: the reservation stays.
        let (_, done) = create("one", "analytics", "fail-once").await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(ddb::list_users(one).await.unwrap().is_empty());
        assert_eq!(
            ddb::username_reserved_by(server, "analytics")
                .await
                .unwrap(),
            Some(one)
        );
        // The other database on the server cannot take over the login.
        let before = sent();
        let (status, res) = create("two", "analytics", "hijack").await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "database.name_conflict");
        assert_eq!(sent(), before);
        // A job whose reservation another database holds never sends the order.
        ddb::reserve_username(server, two, "late", Utc::now())
            .await
            .unwrap();
        let err = user_create_job(
            (*s).clone(),
            "pw".into(),
            "db".into(),
            "one".into(),
            NewUser {
                username: "late".into(),
                read_only: false,
                replication: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "database.name_conflict");
        assert_eq!(sent(), before);
        assert_eq!(
            ddb::username_reserved_by(server, "late").await.unwrap(),
            Some(two)
        );
        // A definite refusal that made nothing gives the login back.
        let (_, done) = create("two", "reporter", "no-wal").await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            ddb::username_reserved_by(server, "reporter").await.unwrap(),
            None
        );
        // The owner retries and completes its login.
        let (_, done) = create("one", "analytics", "pw1").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(ddb::list_users(one).await.unwrap().len(), 1);
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn mysql_user_create_retries_and_sends_recorded_grants_on_rotation(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        let _pg = active_agent_pg_server(&agent).await;

        let my_server = ddb::upsert_server("my", "mysql", "db", "8.4", 3306, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(my_server, "my-root-pw").await.unwrap();
        ddb::set_server_active(my_server, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();
        let db_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "my-app",
                driver: "mysql",
                server_id: my_server,
                database: "my_app",
                locale: None,
                username: "my_app",
                password: "owner-pw",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(db_id, "active", Utc::now())
            .await
            .unwrap();

        // Simulate a first attempt that failed before unlock.
        let (status, res1) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/my-app/users",
            Some(json!({"username": "analytics", "password": "fail-once", "read_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res1}");
        let done1 = crate::api::tests::finished(&s, res1["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done1["status"], "failed", "{done1}");
        // A retry can complete the account without an attempt marker.
        let (status, res2) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/my-app/users",
            Some(json!({"username": "analytics", "password": "pw1", "read_only": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res2}");
        let done2 = crate::api::tests::finished(&s, res2["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done2["status"], "succeeded", "{done2}");
        let run2 = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::DATABASE_USER_CREATE)
            .unwrap();
        assert!(run2.params["recorded_read_only"].is_null());

        // Rotating the now-recorded read_only=true user to read_only=false sends recorded_read_only=true.
        let (status, res3) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections/my-app/users",
            Some(json!({"username": "analytics", "password": "pw2", "read_only": false})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res3}");
        let done3 = crate::api::tests::finished(&s, res3["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done3["status"], "succeeded", "{done3}");
        let run3 = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::DATABASE_USER_CREATE)
            .unwrap();
        assert_eq!(run3.params["recorded_read_only"], true);
        assert_eq!(run3.params["read_only"], false);
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn valkey_server_initialization_uses_only_active_acl_users(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let _pg = active_agent_pg_server(agent).await;

        let vk = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(vk, "vk-root-pw").await.unwrap();
        ddb::set_server_active(vk, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();

        let rules = "on ~app:* resetchannels -@all +@read -@admin -@dangerous -function -script";
        let active_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "vk-active",
                driver: "redis",
                server_id: vk,
                database: "0",
                locale: None,
                username: "vk-active",
                password: "pw-active",
                acl_rules: Some(rules),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(active_id, "active", Utc::now())
            .await
            .unwrap();

        ddb::insert_database(
            &ddb::NewDatabase {
                slug: "vk-pending",
                driver: "redis",
                server_id: vk,
                database: "0",
                locale: None,
                username: "vk-pending",
                password: "pw-pending",
                acl_rules: Some(rules),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();

        let failed_id = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "vk-failed",
                driver: "redis",
                server_id: vk,
                database: "0",
                locale: None,
                username: "vk-failed",
                password: "pw-failed",
                acl_rules: Some(rules),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(failed_id, "failed", Utc::now())
            .await
            .unwrap();

        let users = valkey_users_param(vk).await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["username"], "vk-active");
    }

    #[laravel::test(app = ok_db_agent_app)]
    async fn database_server_fence_blocks_concurrent_ops_on_same_server_and_allows_other_servers(
        app: Application,
    ) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let _pg = active_agent_pg_server(agent).await;

        let vk = ddb::upsert_server("vk", "redis", "db", "8.1", 6379, Utc::now())
            .await
            .unwrap()
            .unwrap();
        ddb::root_password(vk, "vk-root-pw").await.unwrap();
        ddb::set_server_active(vk, "10.0.0.5", None, Utc::now())
            .await
            .unwrap();

        // Hold agent receipts so the first Valkey create stays running.
        agent.hold(true);
        let (status, create_res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "vk-one",
                "server": "vk",
                "patterns": ["one:*"],
                "allow": ["read", "write"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{create_res}");
        let create_op = create_res["data"]["id"].as_str().unwrap().to_owned();

        // Concurrent PATCH require_password=true on the same Valkey server must be refused.
        let (status, close_busy) = call(
            &s,
            Method::PATCH,
            "/api/v1/database-servers/vk",
            Some(json!({"require_password": true})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{close_busy}");
        assert_eq!(close_busy["error"]["code"], "operation.target_busy");

        // Another concurrent create on the same Valkey server must be refused and leave no row.
        let (status, second_busy) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({
                "slug": "vk-two",
                "server": "vk",
                "patterns": ["two:*"],
                "allow": ["read"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{second_busy}");
        assert_eq!(second_busy["error"]["code"], "operation.target_busy");
        assert!(ddb::get_database("vk-two").await.unwrap().is_none());

        // A different server on the same node is NOT fenced by vk's lock.
        let (status, pg_res) = call(
            &s,
            Method::POST,
            "/api/v1/database-connections",
            Some(json!({"slug": "shop-one", "server": "pg"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{pg_res}");
        let pg_op = pg_res["data"]["id"].as_str().unwrap().to_owned();

        // Release the agent; both in-flight ops succeed and release their fences.
        s.bus.release_held();
        assert_eq!(
            crate::api::tests::finished(&s, &create_op).await["status"],
            "succeeded"
        );
        assert_eq!(
            crate::api::tests::finished(&s, &pg_op).await["status"],
            "succeeded"
        );

        // The confirmation succeeds after the server fence is released.
        let (status, close_res) = call(
            &s,
            Method::PATCH,
            "/api/v1/database-servers/vk",
            Some(json!({"require_password": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{close_res}");
        assert_eq!(close_res["data"]["databases_count"], 1);
    }
}
