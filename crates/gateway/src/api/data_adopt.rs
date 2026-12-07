//! In-place adoption of a production data node (`services`): database servers (PostgreSQL and Valkey) with their
//! databases, users and encrypted passwords, live Processes (Docker and systemd), and Node Schedules with atomic
//! old-timer handoff — all without restarting the database servers or Processes.
//!
//! - `GET /nodes/{node}/data`: list adopted database servers, connections, users, Processes and Schedules on `{node}`.
//! - `POST /nodes/{node}/data/inspect`: read-only live inventory of Docker containers, systemd services and timers.
//! - `POST /nodes/{node}/data/adopt`: verify live servers/credentials/Processes (zero restarts), hand off timers
//!   atomically across tick boundaries, and record everything in SQLite in one transaction. Idempotent on repeat.
//! - `POST /nodes/{node}/data/rollback`: re-enable the replaced old timers, remove the Omega Schedule units, and
//!   forget the adopted Omega records without stopping or restarting any database server or Process.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, accepted, data,
    databases::{reserved, system_database, valid_slug, valid_username},
    nodes::find_node,
    projects::processes::{valid_absolute_path, valid_name as valid_process_name},
    schedules::{self, DEFAULT_TIMEOUT},
};
use crate::{
    AppState,
    db::{
        self,
        databases::{self as ddb, AdoptedDatabase, AdoptedServer},
        node_services as nsdb, processes as pdb,
        schedules::{self as sdb, Schedule, desired, status as sched_status},
    },
    operations::{self, JobResult, db_err, is_online},
    redact,
};

/// Operation kinds.
pub mod kind {
    pub const ADOPT: &str = "data.adopt";
    pub const ROLLBACK: &str = "data.adopt_rollback";
}

pub fn routes(route: &mut Router) {
    route.get("/nodes/{node}/data", show);
    route.post("/nodes/{node}/data/inspect", inspect);
    route.post("/nodes/{node}/data/adopt", adopt);
    route.post("/nodes/{node}/data/rollback", rollback);
}

fn valid_container(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn valid_unit(unit: &str, suffix: &str) -> bool {
    unit.len() <= 200
        && unit.strip_suffix(suffix).is_some_and(|stem| {
            !stem.is_empty()
                && !stem.starts_with('-')
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@_.:-".contains(&b))
        })
}

fn private_ipv4(raw: &str, field: &str) -> ApiResult<String> {
    let ip: Ipv4Addr = raw
        .trim()
        .parse()
        .ok()
        .filter(Ipv4Addr::is_private)
        .filter(|ip| !ip.is_loopback())
        .ok_or_else(|| {
            ApiError::validation(format!(
                "{field} must be a private non-loopback IPv4 address"
            ))
        })?;
    Ok(ip.to_string())
}

fn valid_password(password: &str, field: &str) -> ApiResult<()> {
    if password.is_empty() || password.len() > 1024 || password.contains(['\0', '\n', '\r']) {
        return Err(ApiError::validation(format!(
            "{field} must be a non-empty single-line string of at most 1024 bytes"
        )));
    }
    Ok(())
}

async fn require_online_node(node: &str) -> ApiResult<db::Node> {
    let n = find_node(node).await?;
    if !is_online(n.last_seen, Utc::now()) {
        return Err(ApiError::conflict(
            "data.executor_unavailable",
            format!("node {node} is offline"),
        ));
    }
    Ok(n)
}

async fn busy(node: &str) -> crate::db::Result<bool> {
    db::sql(
        "SELECT EXISTS (
             SELECT 1 FROM operations
             WHERE node = ?1 AND status = 'running' AND kind IN ('data.adopt', 'data.adopt_rollback')
         )",
    )?
    .bind(node)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

// ---- show ----

async fn show(Path(node): Path<String>) -> ApiResult {
    find_node(&node).await?;
    let servers = ddb::list_adopted_servers_on_node(&node).await?;
    let mut server_views = Vec::with_capacity(servers.len());
    for s in servers {
        let dbs = ddb::list_databases(Some(s.id), None, 10_000).await?;
        let mut db_views = Vec::with_capacity(dbs.len());
        for d in dbs {
            let users = ddb::list_users(d.id).await?;
            let mut dv = json!(d);
            dv["has_password"] = json!(!d.password.is_empty());
            dv["users"] = json!(users);
            db_views.push(dv);
        }
        let mut sv = json!(s);
        sv["databases"] = json!(db_views);
        server_views.push(sv);
    }
    let processes: Vec<Value> = pdb::list_adopted_on_node(&node)
        .await?
        .into_iter()
        .map(|p| {
            let mut spec = p.spec;
            if let Some(Value::Object(env)) = spec.get_mut("environment") {
                for v in env.values_mut() {
                    *v = json!(redact::REDACTED);
                }
            }
            json!({
                "id": p.id,
                "name": p.name,
                "runtime": p.runtime,
                "runtime_unit": p.runtime_unit,
                "desired_state": p.desired_state,
                "status": p.status,
                "runtime_status": p.runtime_status,
                "adopted": p.adopted,
                "runtime_config": spec,
            })
        })
        .collect();
    let schedules: Vec<Value> = sdb::list_adopted_on_node(&node)
        .await?
        .iter()
        .map(|s| schedules::view(s, false))
        .collect();
    Ok(data(json!({
        "node": node,
        "database_servers": server_views,
        "processes": processes,
        "schedules": schedules,
    })))
}

// ---- inspect (read-only) ----

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectBody {
    #[serde(default)]
    containers: Vec<String>,
    #[serde(default)]
    units: Vec<String>,
    #[serde(default)]
    timers: Vec<String>,
}

async fn inspect(state: Inject<AppState>, Path(node): Path<String>, body: Bytes) -> ApiResult {
    require_online_node(&node).await?;
    let req: InspectBody = if body.iter().all(u8::is_ascii_whitespace) {
        InspectBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::validation(format!("body: {e}")))?
    };
    let out = operations::send_action(
        &state,
        &node,
        action::DATA_ADOPT_INSPECT,
        json!({
            "containers": req.containers,
            "units": req.units,
            "timers": req.timers,
        }),
    )
    .await
    .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "data.inspect_failed", e))?;
    Ok(data(out))
}

// ---- adopt ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptBody {
    #[serde(default)]
    database_servers: Vec<ServerInput>,
    #[serde(default)]
    processes: Vec<ProcessInput>,
    #[serde(default)]
    schedules: Vec<ScheduleInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerInput {
    slug: String,
    driver: String,
    container: String,
    tag: String,
    port: u16,
    address: String,
    #[serde(default)]
    lan_address: Option<String>,
    #[serde(default)]
    bridge_address: Option<String>,
    #[serde(default)]
    root_password: Option<String>,
    #[serde(default)]
    default_open: bool,
    #[serde(default)]
    databases: Vec<DatabaseInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DatabaseInput {
    slug: String,
    #[serde(default)]
    database: String,
    #[serde(default)]
    locale: Option<String>,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    acl_rules: Option<String>,
    #[serde(default)]
    users: Vec<UserInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserInput {
    username: String,
    password: String,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    replication: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessInput {
    name: String,
    runtime: String,
    runtime_unit: String,
    #[serde(default = "default_running")]
    desired_state: String,
    #[serde(default)]
    spec: Map<String, Value>,
}

fn default_running() -> String {
    "running".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleInput {
    name: String,
    calendar: String,
    command: String,
    #[serde(default = "default_timeout")]
    timeout_seconds: i64,
    #[serde(default)]
    working_directory: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default = "default_enabled")]
    desired_timer_state: String,
    replace_timer: String,
}

fn default_timeout() -> i64 {
    DEFAULT_TIMEOUT
}

fn default_enabled() -> String {
    desired::ENABLED.into()
}

/// Validated adoption plan carrying secrets only in memory for the agent call and encrypted DB storage.
struct ValidatedPlan {
    servers: Vec<ValidatedServer>,
    processes: Vec<ValidatedProcess>,
    schedules: Vec<ValidatedSchedule>,
}

struct ValidatedServer {
    slug: String,
    driver: String,
    container: String,
    tag: String,
    port: u16,
    address: String,
    lan_address: Option<String>,
    bridge_address: Option<String>,
    root_password: Option<String>,
    default_open: bool,
    databases: Vec<ValidatedDatabase>,
}

struct ValidatedDatabase {
    slug: String,
    database: String,
    locale: Option<String>,
    username: String,
    password: String,
    acl_rules: Option<String>,
    users: Vec<UserInput>,
}

struct ValidatedProcess {
    name: String,
    runtime: String,
    runtime_unit: String,
    desired_state: String,
    spec: Map<String, Value>,
}

struct ValidatedSchedule {
    /// Existing UUID on repeat adoption, or a fresh UUID for a new Schedule.
    id: String,
    name: String,
    calendar: String,
    command: String,
    timeout_seconds: i64,
    working_directory: String,
    user: Option<String>,
    desired_timer_state: String,
    replace_timer: String,
}

async fn validate_plan(node: &str, body: AdoptBody) -> ApiResult<ValidatedPlan> {
    if body.database_servers.is_empty() && body.processes.is_empty() && body.schedules.is_empty() {
        return Err(ApiError::validation(
            "provide at least one database_server, process or schedule to adopt",
        ));
    }

    // 1. Database servers & databases.
    let mut server_slugs = BTreeSet::new();
    let mut server_ports = BTreeSet::new();
    let mut db_slugs = BTreeSet::new();
    let mut servers = Vec::with_capacity(body.database_servers.len());
    for s in body.database_servers {
        if !valid_slug(&s.slug) {
            return Err(ApiError::validation(format!(
                "database server slug {:?} is invalid",
                s.slug
            )));
        }
        if !server_slugs.insert(s.slug.clone()) {
            return Err(ApiError::validation(format!(
                "duplicate database server slug {}",
                s.slug
            )));
        }
        if !matches!(s.driver.as_str(), "pgsql" | "redis") {
            return Err(ApiError::validation(format!(
                "database server {} driver must be pgsql or redis",
                s.slug
            )));
        }
        if !valid_container(&s.container) {
            return Err(ApiError::validation(format!(
                "database server {} container name is invalid",
                s.slug
            )));
        }
        if s.tag.is_empty() || s.tag.len() > 64 {
            return Err(ApiError::validation(format!(
                "database server {} tag is invalid",
                s.slug
            )));
        }
        if s.port == 0 || !server_ports.insert(s.port) {
            return Err(ApiError::validation(format!(
                "database server {} port {} is invalid or duplicated",
                s.slug, s.port
            )));
        }
        let address = private_ipv4(&s.address, "database_servers[].address")?;
        let lan_address = match &s.lan_address {
            Some(raw) if !raw.trim().is_empty() => {
                Some(private_ipv4(raw, "database_servers[].lan_address")?)
            }
            _ => None,
        };
        let bridge_address = match &s.bridge_address {
            Some(raw) if !raw.trim().is_empty() => {
                Some(private_ipv4(raw, "database_servers[].bridge_address")?)
            }
            _ => None,
        };
        if let Some(pw) = &s.root_password {
            valid_password(pw, "database_servers[].root_password")?;
        }
        if let Some(existing) = ddb::get_server(&s.slug).await?
            && (!existing.adopted || existing.node != node)
        {
            return Err(ApiError::conflict(
                "data.adopt_conflict",
                format!(
                    "database server {} already exists and cannot be adopted on node {node}",
                    s.slug
                ),
            ));
        }
        let mut dbs = Vec::with_capacity(s.databases.len());
        for d in s.databases {
            if !valid_slug(&d.slug) || !db_slugs.insert(d.slug.clone()) {
                return Err(ApiError::validation(format!(
                    "database slug {:?} is invalid or duplicated",
                    d.slug
                )));
            }
            if let Some(existing) = ddb::get_database(&d.slug).await?
                && !existing.adopted
            {
                return Err(ApiError::conflict(
                    "data.adopt_conflict",
                    format!("database {} already exists as a non-adopted record", d.slug),
                ));
            }
            if s.driver == "pgsql" {
                if d.database.is_empty()
                    || d.database.len() > 63
                    || !d
                        .database
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    || system_database(&d.database)
                {
                    return Err(ApiError::validation(format!(
                        "database {} name {:?} is invalid",
                        d.slug, d.database
                    )));
                }
                if !valid_username(&d.username) || reserved(&d.username) {
                    return Err(ApiError::validation(format!(
                        "database {} username {:?} is invalid",
                        d.slug, d.username
                    )));
                }
                if d.locale
                    .as_deref()
                    .is_some_and(|l| !["C", "C.UTF-8"].contains(&l))
                {
                    return Err(ApiError::validation(format!(
                        "database {} locale must be C or C.UTF-8",
                        d.slug
                    )));
                }
                valid_password(&d.password, "databases[].password")?;
            } else {
                // Valkey (`redis`): username may be empty (default user) or ACL name; password required unless open default.
                if !d.username.is_empty()
                    && (d.username.len() > 63
                        || !d
                            .username
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
                {
                    return Err(ApiError::validation(format!(
                        "valkey connection {} username {:?} is invalid",
                        d.slug, d.username
                    )));
                }
                if !d.password.is_empty() || !s.default_open || !d.username.is_empty() {
                    valid_password(&d.password, "databases[].password")?;
                }
            }
            let mut user_names = BTreeSet::new();
            for u in &d.users {
                if !valid_username(&u.username)
                    || reserved(&u.username)
                    || !user_names.insert(u.username.clone())
                {
                    return Err(ApiError::validation(format!(
                        "database {} user {:?} is invalid or duplicated",
                        d.slug, u.username
                    )));
                }
                valid_password(&u.password, "users[].password")?;
            }
            dbs.push(ValidatedDatabase {
                slug: d.slug,
                database: d.database,
                locale: d.locale,
                username: d.username,
                password: d.password,
                acl_rules: d.acl_rules,
                users: d.users,
            });
        }
        servers.push(ValidatedServer {
            slug: s.slug,
            driver: s.driver,
            container: s.container,
            tag: s.tag,
            port: s.port,
            address,
            lan_address,
            bridge_address,
            root_password: s.root_password,
            default_open: s.default_open,
            databases: dbs,
        });
    }

    // 2. Processes.
    let mut proc_names = BTreeSet::new();
    let mut processes = Vec::with_capacity(body.processes.len());
    for p in body.processes {
        if !valid_process_name(&p.name) || !proc_names.insert(p.name.clone()) {
            return Err(ApiError::validation(format!(
                "process name {:?} is invalid or duplicated",
                p.name
            )));
        }
        match p.runtime.as_str() {
            "docker" => {
                if !valid_container(&p.runtime_unit) {
                    return Err(ApiError::validation(format!(
                        "docker process {} runtime_unit {:?} is invalid",
                        p.name, p.runtime_unit
                    )));
                }
            }
            "systemd" => {
                if !valid_unit(&p.runtime_unit, ".service") {
                    return Err(ApiError::validation(format!(
                        "systemd process {} runtime_unit {:?} must be a .service unit name",
                        p.name, p.runtime_unit
                    )));
                }
            }
            _ => {
                return Err(ApiError::validation(format!(
                    "process {} runtime must be docker or systemd",
                    p.name
                )));
            }
        }
        if !matches!(p.desired_state.as_str(), "running" | "stopped") {
            return Err(ApiError::validation(format!(
                "process {} desired_state must be running or stopped",
                p.name
            )));
        }
        if let Some(existing) =
            pdb::find_by_name(&pdb::Owner::Node(node.to_owned()), &p.name).await?
            && !existing.adopted
        {
            return Err(ApiError::conflict(
                "data.adopt_conflict",
                format!(
                    "process {} already exists on node {node} as a non-adopted record",
                    p.name
                ),
            ));
        }
        processes.push(ValidatedProcess {
            name: p.name,
            runtime: p.runtime,
            runtime_unit: p.runtime_unit,
            desired_state: p.desired_state,
            spec: p.spec,
        });
    }

    // 3. Schedules (Node schedules replacing old systemd timers).
    let mut sched_names = BTreeSet::new();
    let mut replaced_timers = BTreeSet::new();
    let mut schedules = Vec::with_capacity(body.schedules.len());
    for s in body.schedules {
        if !sched_names.insert(s.name.clone()) {
            return Err(ApiError::validation(format!(
                "duplicate schedule name {}",
                s.name
            )));
        }
        let calendar = schedules::cron_to_systemd(&s.calendar).unwrap_or(s.calendar);
        schedules::check_spec(&s.name, &calendar, &s.command, s.timeout_seconds)
            .map_err(|(c, m)| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, c, m))?;
        if !valid_unit(&s.replace_timer, ".timer")
            || !replaced_timers.insert(s.replace_timer.clone())
        {
            return Err(ApiError::validation(format!(
                "schedule {} replace_timer {:?} must be a unique .timer unit name",
                s.name, s.replace_timer
            )));
        }
        if !matches!(
            s.desired_timer_state.as_str(),
            desired::ENABLED | desired::DISABLED
        ) {
            return Err(ApiError::validation(format!(
                "schedule {} desired_timer_state must be enabled or disabled",
                s.name
            )));
        }
        let working_directory = match s.working_directory {
            Some(dir) => {
                if !valid_absolute_path(&dir) {
                    return Err(ApiError::validation(format!(
                        "schedule {} working_directory must be an absolute path",
                        s.name
                    )));
                }
                dir
            }
            None => "/".into(),
        };
        if let Some(u) = &s.user
            && (u.is_empty()
                || u.len() > 32
                || !u.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                }))
        {
            return Err(ApiError::validation(format!(
                "schedule {} user {:?} is invalid",
                s.name, u
            )));
        }
        let id = match sdb::by_node_name(node, &s.name).await? {
            Some(existing) => {
                if existing.replaced_timer.as_deref() != Some(s.replace_timer.as_str()) {
                    return Err(ApiError::conflict(
                        "data.adopt_conflict",
                        format!(
                            "schedule {} already exists on node {node} with a different timer binding",
                            s.name
                        ),
                    ));
                }
                existing.id
            }
            None => uuid::Uuid::new_v4().to_string(),
        };
        schedules.push(ValidatedSchedule {
            id,
            name: s.name,
            calendar,
            command: s.command,
            timeout_seconds: s.timeout_seconds,
            working_directory,
            user: s.user,
            desired_timer_state: s.desired_timer_state,
            replace_timer: s.replace_timer,
        });
    }

    Ok(ValidatedPlan {
        servers,
        processes,
        schedules,
    })
}

async fn adopt(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Result<Json<AdoptBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    require_online_node(&node).await?;
    if busy(&node).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("another data adoption Operation holds node {node}"),
        ));
    }
    let plan = validate_plan(&node, body).await?;
    // Safe Operation input: slugs and names only, NEVER passwords, environment values or commands.
    let input = json!({
        "node": node,
        "database_servers": plan.servers.iter().map(|s| json!({
            "slug": s.slug, "driver": s.driver, "container": s.container,
            "port": s.port, "databases_count": s.databases.len(),
        })).collect::<Vec<_>>(),
        "processes": plan.processes.iter().map(|p| json!({
            "name": p.name, "runtime": p.runtime, "runtime_unit": p.runtime_unit,
        })).collect::<Vec<_>>(),
        "schedules": plan.schedules.iter().map(|s| json!({
            "id": s.id, "name": s.name, "replace_timer": s.replace_timer,
        })).collect::<Vec<_>>(),
    });
    let n = node.clone();
    let op = operations::start(&state, &node, kind::ADOPT, input, move |s| {
        adopt_job(s, n, plan)
    })
    .await?;
    Ok(accepted(op))
}

async fn adopt_job(state: AppState, node: String, plan: ValidatedPlan) -> JobResult {
    // Build sealed params for the agent (NATS order params are sealed to the node's X25519 key).
    let params = json!({
        "database_servers": plan.servers.iter().map(|s| json!({
            "slug": s.slug,
            "driver": s.driver,
            "container": s.container,
            "port": s.port,
            "address": s.address,
            "lan_address": s.lan_address,
            "root_password": s.root_password,
            "default_open": s.default_open,
            "databases": s.databases.iter().map(|d| json!({
                "slug": d.slug,
                "database": d.database,
                "username": d.username,
                "password": d.password,
                "users": d.users.iter().map(|u| json!({
                    "username": u.username,
                    "password": u.password,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "processes": plan.processes.iter().map(|p| json!({
            "name": p.name,
            "runtime": p.runtime,
            "runtime_unit": p.runtime_unit,
            "desired_state": p.desired_state,
        })).collect::<Vec<_>>(),
        "schedules": plan.schedules.iter().map(|s| json!({
            "schedule_id": s.id,
            "name": s.name,
            "calendar": s.calendar,
            "command": s.command,
            "timeout_seconds": s.timeout_seconds,
            "working_directory": s.working_directory,
            "user": s.user,
            "desired": s.desired_timer_state,
            "replace_timer": s.replace_timer,
        })).collect::<Vec<_>>(),
    });

    let answer = operations::send_action(&state, &node, action::DATA_ADOPT, params).await?;

    // Commit all adopted records in one transaction.
    let now = Utc::now();
    let recorded = laravel::db::transaction(async |_| {
        let mut any_changed = false;
        let mut server_out = Vec::with_capacity(plan.servers.len());
        let mut db_out = Vec::new();

        for (idx, s) in plan.servers.iter().enumerate() {
            let live = &answer["database_servers"][idx];
            let (server_id, server_changed) = ddb::upsert_adopted_server(
                &AdoptedServer {
                    slug: &s.slug,
                    driver: &s.driver,
                    node: &node,
                    tag: &s.tag,
                    port: i64::from(s.port),
                    address: &s.address,
                    lan_address: s.lan_address.as_deref(),
                    bridge_address: s.bridge_address.as_deref(),
                    container_name: &s.container,
                    root_password: s.root_password.as_deref(),
                    default_open: s.default_open,
                },
                now,
            )
            .await?;
            any_changed |= server_changed;
            for d in &s.databases {
                let (conn_id, mut db_changed) = ddb::upsert_adopted_database(
                    &AdoptedDatabase {
                        slug: &d.slug,
                        driver: &s.driver,
                        server_id,
                        database: &d.database,
                        locale: d.locale.as_deref(),
                        username: &d.username,
                        password: &d.password,
                        lan_host: s.lan_address.as_deref(),
                        acl_rules: d.acl_rules.as_deref(),
                    },
                    now,
                )
                .await?;
                for u in &d.users {
                    let u_changed = ddb::upsert_adopted_user(
                        conn_id,
                        &u.username,
                        &u.password,
                        u.read_only,
                        u.replication,
                        now,
                    )
                    .await?;
                    db_changed |= u_changed;
                }
                any_changed |= db_changed;
                db_out.push(json!({
                    "id": conn_id,
                    "slug": d.slug,
                    "server": s.slug,
                    "changed": db_changed,
                    "users_count": d.users.len(),
                }));
            }
            server_out.push(json!({
                "id": server_id,
                "slug": s.slug,
                "driver": s.driver,
                "container": s.container,
                "port": s.port,
                "address": s.address,
                "lan_address": s.lan_address,
                "pid": live["pid"],
                "started_at": live["started_at"],
                "postmaster_start_time": live["postmaster_start_time"],
                "changed": server_changed,
                "databases_count": s.databases.len(),
            }));
        }

        let mut proc_out = Vec::with_capacity(plan.processes.len());
        for (idx, p) in plan.processes.iter().enumerate() {
            let live = &answer["processes"][idx];
            let observed_status = live["status"].as_str();
            let (proc, changed) = pdb::upsert_adopted_process(
                &pdb::AdoptedProcess {
                    node: &node,
                    name: &p.name,
                    runtime: &p.runtime,
                    runtime_unit: &p.runtime_unit,
                    spec: &p.spec,
                    desired_state: &p.desired_state,
                    runtime_status: observed_status,
                },
                now,
            )
            .await?;
            any_changed |= changed;
            proc_out.push(json!({
                "id": proc.id,
                "name": proc.name,
                "runtime": proc.runtime,
                "runtime_unit": proc.runtime_unit,
                "pid": live["pid"],
                "started_at": live["started_at"],
                "status": observed_status,
                "changed": changed,
            }));
        }

        let mut sched_out = Vec::with_capacity(plan.schedules.len());
        for (idx, s) in plan.schedules.iter().enumerate() {
            let live = &answer["schedules"][idx];
            let agent_changed = live["changed"].as_bool().unwrap_or(true);
            let existing = sdb::get(&s.id).await?;
            let db_changed = match &existing {
                Some(e) => {
                    e.calendar != s.calendar
                        || e.command != s.command
                        || e.timeout_seconds != s.timeout_seconds
                        || e.desired_timer_state != s.desired_timer_state
                        || e.working_directory.as_deref() != Some(s.working_directory.as_str())
                        || e.user != s.user
                        || e.replaced_timer.as_deref() != Some(s.replace_timer.as_str())
                        || e.status != sched_status::ACTIVE
                }
                None => true,
            };
            if db_changed {
                let created_at = existing.as_ref().map_or(now, |e| e.created_at);
                let last_run = existing.map(|e| e.last_run).unwrap_or_default();
                let record = Schedule {
                    id: s.id.clone(),
                    instance_id: None,
                    node: Some(node.clone()),
                    project_schedule_id: None,
                    name: s.name.clone(),
                    calendar: s.calendar.clone(),
                    command: s.command.clone(),
                    timeout_seconds: s.timeout_seconds,
                    desired_timer_state: s.desired_timer_state.clone(),
                    status: sched_status::ACTIVE.into(),
                    failed_step: None,
                    error_code: None,
                    working_directory: Some(s.working_directory.clone()),
                    user: s.user.clone(),
                    replaced_timer: Some(s.replace_timer.clone()),
                    created_at,
                    updated_at: now,
                    last_run,
                };
                sdb::save(&record).await?;
            }
            let changed = agent_changed || db_changed;
            any_changed |= changed;
            sched_out.push(json!({
                "id": s.id,
                "name": s.name,
                "calendar": s.calendar,
                "replace_timer": s.replace_timer,
                "old_timer_state": live["old_timer_state"],
                "new_timer_state": live["new_timer_state"],
                "changed": changed,
            }));
        }

        Ok(json!({
            "node": node,
            "changed": any_changed,
            "database_servers": server_out,
            "databases": db_out,
            "processes": proc_out,
            "schedules": sched_out,
        }))
    })
    .await
    .map_err(db_err)?;

    Ok(recorded)
}

// ---- rollback ----

async fn rollback(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Response> {
    require_online_node(&node).await?;
    if busy(&node).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("another data adoption Operation holds node {node}"),
        ));
    }
    let db_refs = ddb::count_adopted_instance_attachments(&node).await?;
    if db_refs > 0 {
        return Err(ApiError::conflict(
            "data.adopt_in_use",
            format!(
                "{db_refs} Instance database attachment(s) still reference adopted databases on {node}; detach them before rolling back"
            ),
        ));
    }
    let svc_refs = nsdb::count_for_adopted_processes(&node).await?;
    if svc_refs > 0 {
        return Err(ApiError::conflict(
            "data.adopt_in_use",
            format!(
                "{svc_refs} Instance Node service target(s) still reference adopted Processes on {node}; detach them before rolling back"
            ),
        ));
    }
    let adopted_schedules = sdb::list_adopted_on_node(&node).await?;
    let timers: Vec<Value> = adopted_schedules
        .iter()
        .filter_map(|s| {
            s.replaced_timer.as_deref().map(|old| {
                json!({
                    "schedule_id": s.id,
                    "name": s.name,
                    "replace_timer": old,
                    "enable_old": s.desired_timer_state == desired::ENABLED,
                })
            })
        })
        .collect();
    let input = json!({"node": node, "schedules_count": timers.len()});
    let n = node.clone();
    let op = operations::start(&state, &node, kind::ROLLBACK, input, move |s| {
        rollback_job(s, n, timers)
    })
    .await?;
    Ok(accepted(op))
}

async fn rollback_job(state: AppState, node: String, timers: Vec<Value>) -> JobResult {
    let agent_out = if timers.is_empty() {
        json!({"restored": []})
    } else {
        operations::send_action(
            &state,
            &node,
            action::DATA_ADOPT_ROLLBACK,
            json!({"schedules": timers}),
        )
        .await?
    };
    let (removed_schedules, removed_processes, removed_servers) =
        laravel::db::transaction(async |_| {
            let rs = sdb::delete_adopted_on_node(&node).await?;
            let rp = pdb::delete_adopted_on_node(&node).await?;
            let rd = ddb::delete_adopted_on_node(&node).await?;
            Ok((rs, rp, rd))
        })
        .await
        .map_err(db_err)?;
    Ok(json!({
        "node": node,
        "restored_timers": agent_out["restored"],
        "removed_schedules": removed_schedules,
        "removed_processes": removed_processes,
        "removed_database_servers": removed_servers,
    }))
}

#[cfg(test)]
#[path = "data_adopt_tests.rs"]
mod tests;
