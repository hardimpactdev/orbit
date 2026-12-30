//! Instance routes: create, list, show and destroy Instances, found by id, and each Project's setup steps.
//!
//! As in Orbit, a Project's first Instance is its `default` (the name `default`, or the Project's default branch name):
//! its container comes from the Instance image and becomes the Project's seed. Every other Instance is a copy of the
//! default's seed on its node or a verified replica. Creates, deploys and destroys run as Operations (202). A deploy moves the
//! default to its branch's new commit and retakes the seed; clones are refused while it runs.

pub mod attachments;
mod auto_deploy;
mod deploy_steps;
mod deployment_source;
mod deployments;
mod environment;
mod exec;
mod logs;
mod mailpit;
pub mod node_services;
pub mod power;
pub use power::{sleep_for_task, wake_for_task};
#[cfg(test)]
mod annotation_resolve_tests;
mod production;
mod promote;
mod rename;
pub mod replicas;
mod resolve;
#[cfg(test)]
mod resolve_tests;
pub mod schedule_runs;
pub mod setup;
pub use orbit_hub_projects::api::projects::setup_steps;
pub use orbit_hub_projects::api::projects::teardown_steps;
pub mod transfer;

use std::io::Read as _;

use axum::{
    Json,
    extract::{Extension, Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{
        self, conn as cdb, databases as ddb,
        instances::{
            self as idb, ARM_DEFAULT, DEFAULT, Instance, NewInstance, RestrictedGuestOwner, status,
        },
        projects::{self as pdb, Project},
        routes::{self as rdb, NewRoute},
    },
    operations::{
        self, attach,
        instances::{self as ops, AttachDatabase, DEVELOPMENT, WORKSPACE},
    },
};

use super::projects::rules::{self, Errors, ProjectType};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("instance:list", "/instances", list);
    route.post("instance:create", "/instances", create);
    // The literal path comes before the numeric Instance routes, so `resolve` is never an Instance ID.
    route.defined(
        &orbit_hub_operations::instance_resolve::OPERATION,
        resolve::resolve,
    );
    super::annotations::routes(route);
    route.get("instance:show", "/instances/{instance}", show);
    route.delete("instance:destroy", "/instances/{instance}", destroy);
    route.post("instance:deploy", "/instances/{instance}/deploy", deploy);
    route.post(
        "instance:setup",
        "/instances/{instance}/setup",
        setup::start,
    );
    route.post("instance:exec", "/instances/{instance}/exec", exec::start);
    // A model runs commands in its own checkout; this route serves the Hub's own callers.
    route.http_only("instance:exec");
    route.post(
        "schedule-run:complete",
        "/schedule-runs/{run}/complete",
        schedule_runs::complete,
    );
    route.post(
        "schedule-run:publish",
        "/schedule-runs/{run}/publish",
        schedule_runs::publish,
    );
    route.post(
        "schedule-run:repair",
        "/schedule-runs/{run}/repair",
        schedule_runs::repair::repair,
    );
    // Only what runs the workflow knows how it ended.
    route.http_only("schedule-run:complete");
    route.http_only("schedule-run:publish");
    route.http_only("schedule-run:repair");
    route.post(
        "instance:mailpit:setup",
        "/instances/{instance}/mailpit/setup",
        mailpit::start,
    );
    production::routes(route);
    deploy_steps::routes(route);
    deployments::routes(route);
    deployment_source::routes(route);
    auto_deploy::routes(route);
    environment::routes(route);
    setup_steps::routes(route);
    teardown_steps::routes(route);
    attachments::routes(route);
    node_services::routes(route);
    power::routes(route);
    transfer::routes(route);
    promote::routes(route);
    rename::routes(route);
    replicas::routes(route);
    logs::routes(route);
}

/// The Instance as the API shows it, with its Conn Server's environment id and URL. Its `.env` values never show.
fn view(i: Instance, p: &Project, conn: Option<cdb::Environment>) -> Value {
    let effective_root = i.root.clone().or_else(|| p.root.clone());
    let web_port = ops::instance_serves_web(&i, p).then_some(crate::db::routes::WEB_PORT);
    let url = i.domain.as_ref().map(|d| format!("https://{d}"));
    let seed = i
        .seed_snapshot
        .as_ref()
        .map(|s| json!({"snapshot": s, "commit": i.seed_commit}));
    json!({
        "id": i.id,
        "project": p.slug,
        "project_id": i.project_id,
        "node": i.node,
        "worker_node": i.worker_node,
        "name": i.name,
        "default": i.is_default(),
        "status": i.status,
        "branch": i.branch,
        "root": i.root,
        "effective_root": effective_root,
        "domain": i.domain,
        "url": url,
        "container": i.container,
        "address": i.address,
        "web_port": web_port,
        "checkout_path": WORKSPACE,
        "starting_commit": i.starting_commit,
        "source_instance_id": i.source_instance_id,
        "seed": seed,
        "kind": i.kind,
        "candidate_instance_id": i.candidate_instance_id,
        "release": i.is_production().then(|| json!({
            "live": i.release_live, "old": i.release_old, "artifact": i.release_artifact,
        })),
        "deployment_branch": i.deployment_branch,
        "selected_branch": i.branch,
        "shared_paths": i.is_production().then(|| production::shared_paths(&i, p)),
        "auto_deploy": i.supports_deploy().then(|| auto_deploy::view(&i)),
        "power": i.power,
        "ip": i.ip,
        "remote_control": i.remote_control,
        "never_sleep": i.never_sleep,
        "metrics": i.metrics,
        // The Instance's own minor overrides, and the minors it runs with: each override, else the Project's.
        "php_version": i.php_version,
        "bun_version": i.bun_version,
        "runtime": {
            "php": i.php_version.as_ref().or(p.php_version.as_ref()),
            "bun": i.bun_version.as_ref().or(p.bun_version.as_ref()),
        },
        "conn": conn.map(|c| json!({"environment_id": c.environment_id, "url": c.url})),
        "created_at": i.created_at,
        "updated_at": i.updated_at,
    })
}

async fn project_of(i: &Instance) -> ApiResult<Project> {
    Ok(pdb::get_project_by_id(i.project_id)
        .await?
        .expect("an Instance's Project exists"))
}

async fn find(id: &str) -> ApiResult<Instance> {
    let not_found = || ApiError::not_found(format!("instance {id} not found"));
    let id: i64 = id.parse().map_err(|_| not_found())?;
    idb::get(id).await?.ok_or_else(not_found)
}

/// An active development Instance with no lifecycle Operation running (Orbit's `instance.production_refused` and
/// `instance.lifecycle_busy`); `inactive` is the code for one that is not active.
async fn settled(id: &str, inactive: &'static str) -> ApiResult<Instance> {
    let i = find(id).await?;
    if i.is_production() {
        return Err(ApiError::conflict(
            "instance.production_refused",
            "This accepts only a development Instance.",
        ));
    }
    active_unbusy(&i, inactive).await?;
    Ok(i)
}

async fn active_unbusy(i: &Instance, inactive: &'static str) -> ApiResult<()> {
    if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            "The Instance is busy with another lifecycle operation.",
        ));
    }
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            inactive,
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    Ok(())
}

// ---- create ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    project: Option<Value>,
    node: Option<Value>,
    name: Option<Value>,
    branch: Option<Value>,
    root: Option<Value>,
    domain: Option<Value>,
    seed_archive: Option<Value>,
    databases: Option<Value>,
    php_version: Option<Value>,
    bun_version: Option<Value>,
    stage: Option<Value>,
    restricted: Option<Value>,
    schedule_run_id: Option<Value>,
}

#[derive(Clone)]
struct Create {
    project: String,
    node: String,
    name: String,
    branch: Option<String>,
    root: Option<String>,
    domain: Option<String>,
    seed_archive: Option<Value>,
    databases: Vec<AttachDatabase>,
    /// The Instance's PHP and Bun minor overrides; `None` takes the Project's.
    php_version: Option<String>,
    bun_version: Option<String>,
    /// `stage: "default"`: a nested default staged beside the Project's default, which a promotion makes the default.
    stage_default: bool,
    /// A macOS runner: the Instance is a `VMPal` clone of the typed template on that node, not a copy of the default.
    runner: Option<orbit_extension::MacRunner>,
    /// The one other copy of a restricted clone's start: placement passes over the Linux node it failed on.
    elsewhere: Option<orbit_extension::Elsewhere>,
}

/// Validates optional `databases` on `instance:create`: a list of at most 16 entries, each either
/// a database connection slug string (prefix `DB`) or `{slug, prefix?}`. Duplicate prefixes are refused.
fn check_create_databases(e: &mut Errors, value: &Value) -> Vec<AttachDatabase> {
    let Some(items) = value.as_array() else {
        e.add(
            "databases",
            "must be an array of database slugs or {slug, prefix}",
        );
        return Vec::new();
    };
    if items.len() > 16 {
        e.add("databases", "must contain at most 16 database attachments");
        return Vec::new();
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen_prefixes = std::collections::BTreeSet::new();
    for (idx, item) in items.iter().enumerate() {
        let field = format!("databases.{idx}");
        let (slug, prefix) = match item {
            Value::String(s) => (s.as_str(), attach::DEFAULT_PREFIX),
            Value::Object(map) => {
                if let Some(unknown) = map
                    .keys()
                    .find(|k| !matches!(k.as_str(), "slug" | "prefix"))
                {
                    e.add(&field, format!("unknown field {unknown}"));
                    continue;
                }
                let Some(slug) = map.get("slug").and_then(Value::as_str) else {
                    e.add(&field, "slug must be a string");
                    continue;
                };
                let prefix = match map.get("prefix") {
                    None | Some(Value::Null) => attach::DEFAULT_PREFIX,
                    Some(Value::String(p)) => p.as_str(),
                    Some(_) => {
                        e.add(&field, "prefix must be a string");
                        continue;
                    }
                };
                (slug, prefix)
            }
            _ => {
                e.add(
                    &field,
                    "must be a database slug string or {slug, prefix} object",
                );
                continue;
            }
        };
        if !crate::validation::database_slug(slug) {
            e.add(
                &field,
                "slug must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
            );
            continue;
        }
        if !attach::valid_prefix(prefix) {
            e.add(
                &field,
                "prefix must be an uppercase name of at most 32 characters that starts with a letter",
            );
            continue;
        }
        if !seen_prefixes.insert(prefix.to_owned()) {
            e.add(&field, format!("duplicate database prefix {prefix}"));
            continue;
        }
        out.push(AttachDatabase {
            slug: slug.to_owned(),
            prefix: prefix.to_owned(),
        });
    }
    out
}

/// The largest seed archive, as the transfer of an Instance's export allows.
pub const SEED_ARCHIVE_LIMIT: u64 = 16 << 30;

/// A seed archive's object name, as `POST /seed-archives` gave it: 8 to 64 letters, digits, `-` or `_`.
pub fn valid_archive_name(n: &str) -> bool {
    (8..=64).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `{name, sha256, bytes}` of an uploaded seed archive.
fn check_seed_archive(e: &mut Errors, v: &Value) {
    let ok = v.as_object().is_some_and(|o| o.len() == 3)
        && v["name"].as_str().is_some_and(valid_archive_name)
        && v["sha256"].as_str().is_some_and(|s| {
            s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        && v["bytes"]
            .as_u64()
            .is_some_and(|b| (1..=SEED_ARCHIVE_LIMIT).contains(&b));
    if !ok {
        e.add(
            "seed_archive",
            "must be {name, sha256, bytes} as POST /seed-archives answered",
        );
    }
}

/// An Instance name: lowercase letters, digits and inner hyphens, at most 63.
fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

fn validate_create(b: &CreateBody) -> Result<Create, ApiError> {
    let mut e = Errors::default();
    let project = e.required_str("project", &b.project);
    let node = e.required_str("node", &b.node);
    let name = e.required_str("name", &b.name);
    if let Some(n) = name
        && !valid_name(n)
    {
        e.add(
            "name",
            "must be 1 to 63 lowercase letters, digits or inner hyphens",
        );
    }
    let branch = e.optional_str("branch", &b.branch);
    if let Some(br) = branch {
        rules::check_branch(&mut e, "branch", br);
    }
    let root = e.optional_str("root", &b.root);
    let domain = e.optional_str("domain", &b.domain).and_then(|d| {
        let normalized = crate::api::routes::normalize_domain(d);
        if normalized.is_none() {
            e.add(
                "domain",
                "must be a hostname of at least two labels (letters, digits and -), with no wildcards, at most 253",
            );
        }
        normalized
    });
    let seed_archive = b.seed_archive.clone().filter(|v| !v.is_null());
    if let Some(a) = &seed_archive {
        check_seed_archive(&mut e, a);
    }
    let databases = match b.databases.as_ref().filter(|v| !v.is_null()) {
        Some(v) => check_create_databases(&mut e, v),
        None => Vec::new(),
    };
    let php_version = e
        .runtime_minor("php_version", orbit_proto::runtimes::php(), &b.php_version)
        .flatten();
    let bun_version = e
        .runtime_minor("bun_version", orbit_proto::runtimes::bun(), &b.bun_version)
        .flatten();
    let stage_default = match &b.stage {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) if s == "default" => true,
        Some(_) => {
            e.add("stage", "must be \"default\" or null");
            false
        }
    };
    if stage_default {
        for (field, given) in [
            ("branch", branch.is_some()),
            ("domain", domain.is_some()),
            ("seed_archive", seed_archive.is_some()),
            ("databases", !databases.is_empty()),
        ] {
            if given {
                e.add(
                    field,
                    "a staged default follows the Project's default branch and takes no domain, seed archive or databases",
                );
            }
        }
    }
    e.finish()?;
    Ok(Create {
        project: project.expect("validated").to_owned(),
        node: node.expect("validated").to_owned(),
        name: name.expect("validated").to_owned(),
        branch: branch.map(str::to_owned),
        root: root.map(str::to_owned),
        domain,
        seed_archive,
        databases,
        php_version,
        bun_version,
        stage_default,
        runner: None,
        elsewhere: None,
    })
}

/// A create with `restricted: true`: a disposable task copy that the Hub places, on a branch named after it.
struct CreateRestricted<'a> {
    project: &'a str,
    owner: RestrictedOwner<'a>,
}

enum RestrictedOwner<'a> {
    /// The caller, who names it.
    Caller(&'a str),
    /// The run of a `workflow`, which it is named after.
    Run(&'a str),
}

/// The restricted create `b` asks for; `None` for any other create.
fn validate_restricted(b: &CreateBody) -> ApiResult<Option<CreateRestricted<'_>>> {
    let mut e = Errors::default();
    let restricted = match &b.restricted {
        None | Some(Value::Null) => false,
        Some(Value::Bool(restricted)) => *restricted,
        Some(_) => {
            e.add("restricted", "must be true or false");
            false
        }
    };
    let run = e.optional_str("schedule_run_id", &b.schedule_run_id);
    if run.is_some_and(|run| uuid::Uuid::parse_str(run).is_err()) {
        e.add("schedule_run_id", "must be the UUID of a run");
    }
    if !restricted {
        if run.is_some() {
            e.add("schedule_run_id", "needs restricted: true");
        }
        e.finish()?;
        return Ok(None);
    }
    for (field, value) in [
        ("node", &b.node),
        ("branch", &b.branch),
        ("root", &b.root),
        ("domain", &b.domain),
        ("seed_archive", &b.seed_archive),
        ("databases", &b.databases),
        ("php_version", &b.php_version),
        ("bun_version", &b.bun_version),
        ("stage", &b.stage),
    ] {
        if value.as_ref().is_some_and(|value| !value.is_null()) {
            e.add(
                field,
                "must be left out: the Hub places a restricted Instance, on a branch named after it",
            );
        }
    }
    let project = e.required_str("project", &b.project);
    let owner = if let Some(run) = run {
        if b.name.as_ref().is_some_and(|name| !name.is_null()) {
            e.add(
                "name",
                "must be left out: the Instance is named after its run",
            );
        }
        RestrictedOwner::Run(run)
    } else {
        let name = e.required_str("name", &b.name);
        if name.is_some_and(|name| !valid_name(name)) {
            e.add(
                "name",
                "must be 1 to 63 lowercase letters, digits or inner hyphens",
            );
        } else if name.is_some_and(|name| {
            matches!(name, DEFAULT | ARM_DEFAULT | "production")
                || name.starts_with(schedule_runs::NAME_PREFIX)
        }) {
            e.add("name", "is reserved");
        }
        RestrictedOwner::Caller(name.unwrap_or_default())
    };
    e.finish()?;
    Ok(Some(CreateRestricted {
        project: project.expect("validated"),
        owner,
    }))
}

/// `default`, or the Project's default branch name, names the default (Orbit's `DefaultInstanceName`).
fn resolve_name(p: &Project, name: &str) -> String {
    if p.default_branch.as_deref() == Some(name) {
        DEFAULT.to_owned()
    } else {
        name.to_owned()
    }
}

/// Orbit's development `.env` values: the Project's name, `development`, debug on, the Instance's own Route URL when
/// it has a domain, and for a Laravel app a new `APP_KEY`, or a copy's default's key, which the copied data is
/// encrypted with. An adopted seed (`adopted`) keeps the key its `.env` holds, so its default records none, and a copy
/// of it then renders none either: the copy keeps the seed's.
fn environment(
    p: &Project,
    domain: Option<&str>,
    default: Option<&Instance>,
    adopted: bool,
) -> ApiResult<Map<String, Value>> {
    let mut env = Map::new();
    env.insert("APP_NAME".into(), json!(p.name));
    env.insert("APP_ENV".into(), json!(DEVELOPMENT));
    env.insert("APP_DEBUG".into(), json!("true"));
    if let Some(d) = domain {
        env.insert("APP_URL".into(), json!(format!("https://{d}")));
    }
    if p.kind == ProjectType::LaravelApp.as_str() {
        let key = match default {
            Some(d) => d.environment.get("APP_KEY").cloned(),
            None if adopted => None,
            None => Some(json!(laravel_key()?)),
        };
        if let Some(key) = key {
            env.insert("APP_KEY".into(), key);
        }
    }
    Ok(env)
}

/// `base64:` and 32 random bytes, as `php artisan key:generate` writes it.
fn laravel_key() -> ApiResult<String> {
    let mut buf = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|err| {
            tracing::error!(%err, "read /dev/urandom");
            ApiError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "no random source",
            )
        })?;
    Ok(format!("base64:{}", base64(&buf)))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Ported from `php:StartDevelopmentInstanceCreateAction::assertRetry`: a retry of an existing development
/// Instance must keep the same placement (`node`, `root`, `branch`, `domain`) and cannot run while it is being
/// removed.
fn assert_retry(existing: &Instance, p: &Project, node: &str, c: &Create) -> ApiResult<()> {
    if existing.status == status::DESTROYING {
        return Err(ApiError::conflict(
            "instance.removal_conflict",
            format!("Instance [{}] is being removed.", existing.name),
        ));
    }
    // A default and a staged default follow the Project's default branch.
    let branch_matches = match (&c.branch, existing.has_own_seed() || c.stage_default) {
        (Some(b), _) => existing.branch.as_deref() == Some(b.as_str()),
        (None, true) => {
            p.default_branch.is_none() || existing.branch.as_deref() == p.default_branch.as_deref()
        }
        (None, false) => existing.branch.as_deref() == Some(existing.name.as_str()),
    };
    if existing.is_production()
        || existing.node != node
        || existing.root != c.root
        || !branch_matches
        || existing.domain != c.domain
    {
        return Err(ApiError::conflict(
            "instance.placement_conflict",
            "Instance placement is immutable.",
        ));
    }
    Ok(())
}

/// The placement of a restricted Linux clone whose name already holds this Project's restricted Linux copy: that copy's
/// recorded `node` and `root`, not the current default's, so a promotion between its create and a retry never moves
/// it. Only a copy with the restricted marker matches, not a production Instance or a macOS VM; anything else under
/// the name keeps the default's placement, and [`create_instance`] refuses it. Every other retry check still runs on the
/// record (branch, `domain`, stage, nesting, restriction, template, source and seed).
async fn recorded_placement(
    p: &Project,
    c: &Create,
    restricted: bool,
) -> ApiResult<Option<Create>> {
    if !restricted || c.runner.is_some() {
        return Ok(None);
    }
    let Some(existing) = idb::by_name(p.id, &resolve_name(p, &c.name)).await? else {
        return Ok(None);
    };
    if existing.is_production()
        || existing.source_instance_id.is_none()
        || !idb::restricted_guest(existing.id).await?
        || idb::vm_template(existing.id).await?.is_some()
    {
        return Ok(None);
    }
    Ok(Some(Create {
        node: existing.node,
        root: existing.root,
        php_version: existing.php_version,
        bun_version: existing.bun_version,
        ..c.clone()
    }))
}

fn is_linux_app_dev(node: &db::Node) -> bool {
    node.agent
        && node.platform == "linux"
        && node
            .roles
            .iter()
            .any(|r| r.role == "app-dev" && r.status == "active")
}

/// The guest credential restrictions a new Instance gets, and the files its agent's home starts with.
struct Guest {
    owner: RestrictedGuestOwner,
    files: Vec<orbit_proto::instance::AgentHomeFile>,
}

struct ReadyTaskCandidate {
    node: db::Node,
    occupied: usize,
    cap: u16,
    is_default: bool,
}

/// Whether core would admit the Linux start that reserved `name` now. A capacity signal can concern a different Project,
/// so the queue asks this of every start in its order. This snapshot reserves nothing. A failed copy under the name is
/// created again on its own node, so that node decides. A start waits for an offline node, as its create would fail.
pub async fn check_linux_task_placement(
    state: &AppState,
    project: i64,
    name: &str,
    excluded: Option<&str>,
) -> ApiResult<()> {
    let p = pdb::get_project_by_id(project)
        .await?
        .ok_or_else(|| ApiError::not_found("Project"))?;
    let kind = p
        .kind
        .parse()
        .map_err(|error| ApiError::validation("type", error))?;
    if let Some(copy) = idb::by_name(p.id, name).await? {
        return match db::get_node(&copy.node).await? {
            Some(node) if copy.status == status::FAILED => {
                let nested = db::nested_fleets::instance(copy.id).await?.is_some();
                enforce_pinned_linux_task_capacity(state, p.id, &node, nested).await
            }
            // Admitted already, or for the attempt itself to refuse.
            _ => Ok(()),
        };
    }
    let (node, ..) = linux_task_node(state, &p, kind, excluded).await?;
    if !state.presence.is_online(&node.name) {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
            format!(
                "Linux task node {} is currently offline; the start will wait until it comes online.",
                node.name
            ),
        ));
    }
    Ok(())
}

/// Places a fresh restricted Linux clone for `owner` inside [`create_instance`]'s SQLite write transaction, on the
/// Project's default node or a node with a ready, verified same-cluster replica: a task Instance where task slots are free
/// ([`linux_task_node`]), a caller's as any feature Instance ([`caller_node`]).
async fn select_restricted_placement(
    state: &AppState,
    p: &Project,
    kind: ProjectType,
    c: &Create,
    owner: RestrictedGuestOwner,
) -> ApiResult<(Create, db::Node, Instance, bool)> {
    let (selected, seed, nested) = if owner.is_task() {
        let excluded = c.elsewhere.as_ref().map(|e| e.node.as_str());
        linux_task_node(state, p, kind, excluded).await?
    } else {
        caller_node(state, p, kind).await?
    };
    let placed = Create {
        node: selected.name.clone(),
        root: seed.root.clone(),
        php_version: seed.php_version.clone(),
        bun_version: seed.bun_version.clone(),
        ..c.clone()
    };
    Ok((placed, selected, seed, nested))
}

/// The default a task copy is cloned from, its node, and the nodes of its enabled replicas.
struct TaskNodes {
    seed: Instance,
    nested: bool,
    /// The `task_slots` a copy takes.
    needed: usize,
    seed_node: Option<db::Node>,
    replica_nodes: Vec<db::Node>,
    arm: Option<Instance>,
}

impl TaskNodes {
    async fn read(p: &Project) -> ApiResult<Self> {
        let seed = idb::by_name(p.id, DEFAULT).await?.ok_or_else(|| {
            ApiError::conflict(
                "instance.default_missing",
                "The Project has no default Instance.",
            )
        })?;
        let mut seen = std::collections::BTreeSet::from([seed.node.clone()]);
        let mut replica_nodes = Vec::new();
        let nested = db::nested_fleets::instance(seed.id).await?.is_some();
        let arm = if !nested && p.kind == "laravel-app" {
            idb::by_name(p.id, ARM_DEFAULT)
                .await?
                .filter(Instance::is_arm_default)
        } else {
            None
        };
        if let Some(build) = &arm
            && let Some(node) = db::get_node(&build.node).await?
            && node.is_linux_arm64()
            && seen.insert(node.name.clone())
        {
            replica_nodes.push(node);
        }
        let mut rows = db::replicas::list(seed.id, None).await?;
        if let Some(build) = &arm {
            rows.extend(db::replicas::list(build.id, None).await?);
        }
        for row in rows {
            if row.enabled
                && seen.insert(row.destination.clone())
                && let Some(node) = db::get_node(&row.destination).await?
            {
                replica_nodes.push(node);
            }
        }
        Ok(Self {
            nested,
            arm,
            needed: db::nested_fleets::slot_weight(p.id).await?,
            seed_node: db::get_node(&seed.node).await?,
            seed,
            replica_nodes,
        })
    }

    fn seed_for(&self, node: &db::Node) -> &Instance {
        if node.is_linux_arm64()
            && let Some(arm) = &self.arm
        {
            return arm;
        }
        &self.seed
    }

    /// Whether a node's settings say which nodes take tasks. Otherwise the default's node alone does.
    fn explicit(&self) -> bool {
        let of_seed = self
            .seed_node
            .as_ref()
            .and_then(|n| n.settings.task_instances);
        of_seed.is_some()
            || self
                .replica_nodes
                .iter()
                .any(|n| is_linux_app_dev(n) && n.settings.task_instances == Some(true))
    }

    /// The nodes that take task copies, and their slots, without `excluded`: the managed Linux `app-dev` nodes with
    /// `task_instances = true` and `task_slots >= 1`, or, while no node's settings say so, the default's node alone. A
    /// start that leaves a failed node waits for free slots, never for a higher ceiling, so with `excluded` a node whose
    /// `task_slots` are fewer than one copy takes is no candidate.
    fn candidates(&self, excluded: Option<&str>) -> Vec<(&db::Node, u16)> {
        let explicit = self.explicit();
        let replicas = self.replica_nodes.iter().filter(|_| explicit);
        self.seed_node
            .iter()
            .chain(replicas)
            .filter(|n| is_linux_app_dev(n) && Some(n.name.as_str()) != excluded)
            .filter(|n| !self.nested || !n.is_linux_arm64())
            .filter(|n| !explicit || n.settings.task_instances == Some(true))
            .filter_map(|n| {
                let slots = n.settings.task_slots.or((!explicit).then_some(u16::MAX));
                let fits =
                    |s: &u16| *s >= 1 && (excluded.is_none() || usize::from(*s) >= self.needed);
                Some((n, slots.filter(fits)?))
            })
            .collect()
    }

    /// Whether candidate `node` can take a copy, free slots aside.
    async fn fitness(&self, state: &AppState, node: &db::Node) -> ApiResult<Fitness> {
        if !state.presence.is_online(&node.name)
            || state.node_states.provider_clis_failed(&node.name)
            || (self.nested && nested_ready(state, node).is_err())
            || conn_address(node).is_err()
            || db::role_relocation_running("app-dev", Some(&node.name)).await?
        {
            return Ok(Fitness::Unfit);
        }
        let seed = self.seed_for(node);
        if seed.is_arm_default()
            && (!same_revision(&self.seed, seed) || settled_seed(seed).await.is_err())
        {
            return Ok(Fitness::Unfit);
        }
        if node.name == seed.node || replicas::ready(state, seed, &node.name).await.is_ok() {
            return Ok(Fitness::Ready);
        }
        Ok(if replicas::refreshing(state, seed, &node.name).await? {
            Fitness::Refreshing
        } else {
            Fitness::Unfit
        })
    }
}

/// How far a Linux task node is from taking a copy, free slots aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fitness {
    Ready,
    /// Its replica of the default's newest seed is on its way.
    Refreshing,
    /// Offline, moving, or without a replica that will become ready by itself.
    Unfit,
}

/// Whether a start whose copy failed on `node` has another node to go to: one that is ready now, so the failed copy may
/// go. Free slots do not matter, since the start can wait for one, and neither does a deployment of the default that
/// waits or runs: the current seed stays usable on that node until a newer one replaces it.
pub async fn other_linux_task_node(state: &AppState, project: i64, node: &str) -> ApiResult<bool> {
    let p = pdb::get_project_by_id(project)
        .await?
        .ok_or_else(|| ApiError::not_found("Project"))?;
    let nodes = TaskNodes::read(&p).await?;
    if nodes.seed.status != status::ACTIVE || nodes.seed.seed_snapshot.is_none() {
        return Ok(false);
    }
    for (other, _) in nodes.candidates(Some(node)) {
        if nodes.fitness(state, other).await? == Fitness::Ready {
            return Ok(true);
        }
    }
    Ok(false)
}

/// With `excluded`, a start already failed on that node: it is no candidate, but it still counts for the fleet's opt-in.
/// The start then waits only while another node can still take it, which is checked before anything else, so a seed in
/// flight or a full fleet never hides that the last one is lost. A slot that a wake holds is taken for it, recorded or not,
/// and a node whose next free slots a deferred wake waits for takes no copy, also while it still has a free slot.
async fn linux_task_node(
    state: &AppState,
    p: &Project,
    kind: ProjectType,
    excluded: Option<&str>,
) -> ApiResult<(db::Node, Instance, bool)> {
    let nodes = TaskNodes::read(p).await?;
    if excluded.is_none() {
        settled_seed(&nodes.seed).await?;
    }
    check_seed_root(&nodes.seed, kind)?;

    let selected = if excluded.is_none() && !nodes.explicit() {
        // Legacy unconfigured fallback: treat `seed.node` alone as opted in (respecting its
        // `task_slots` if set, otherwise uncapped). Never send tasks to unconfigured replicas.
        let Some(node) = nodes.seed_node.clone().filter(is_linux_app_dev) else {
            return Err(ApiError::conflict(
                orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE,
                format!(
                    "No eligible Linux app-dev node is available to host task Instances for project {}.",
                    p.slug
                ),
            ));
        };
        if nodes.nested {
            nested_ready(state, &node)?;
        }
        refuse_held_up_task_node(state, &node).await?;
        refuse_full_task_node(&node, nodes.needed).await?;
        refuse_reserved_task_node(&node).await?;
        node
    } else {
        // Explicit opt-in mode, or a start that left a node: only the candidates are eligible.
        let candidates = nodes.candidates(excluded);
        if candidates.is_empty() {
            return Err(ApiError::conflict(
                orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE,
                format!(
                    "No eligible Linux app-dev node is opted in to run task Instances for project {}.",
                    p.slug
                ),
            ));
        }

        let mut fit = Vec::new();
        let mut refreshing = false;
        for (node, cap) in candidates {
            match nodes.fitness(state, node).await? {
                Fitness::Ready => fit.push((node, cap)),
                Fitness::Refreshing => refreshing = true,
                Fitness::Unfit => {}
            }
        }
        if let Some(excluded) = excluded {
            if fit.is_empty() && !refreshing {
                return Err(ApiError::conflict(
                    orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE,
                    format!(
                        "No Linux task node for project {} other than {excluded} is online with a replica of the default.",
                        p.slug
                    ),
                ));
            }
            settled_seed(&nodes.seed).await?;
        }
        let reserved = crate::extensions::linux_nodes_reserved_for_wakes().await?;
        let mut ready = Vec::new();
        for (node, cap) in fit {
            if reserved.contains(&node.name) {
                continue;
            }
            if cdb::free_port(&node.name, state.conn_ports)
                .await?
                .is_none()
            {
                continue;
            }
            let slots = task_slots(&node.name, nodes.needed).await?;
            if !slots.fit(cap) {
                continue;
            }
            ready.push(ReadyTaskCandidate {
                is_default: node.name == nodes.seed_for(node).node,
                node: node.clone(),
                occupied: slots.used,
                cap,
            });
        }
        if ready.is_empty() {
            return Err(ApiError::new(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
                format!(
                    "Every eligible Linux task node for project {} currently has fewer than {} free task slots, keeps them for a task wake that waits, is offline, or waits on a ready replica.",
                    p.slug, nodes.needed
                ),
            ));
        }
        ready.sort_by(|a, b| {
            let lhs = (a.occupied as u64) * u64::from(b.cap);
            let rhs = (b.occupied as u64) * u64::from(a.cap);
            let a_free = usize::from(a.cap).saturating_sub(a.occupied);
            let b_free = usize::from(b.cap).saturating_sub(b.occupied);
            b.node
                .is_linux_arm64()
                .cmp(&a.node.is_linux_arm64())
                .then_with(|| lhs.cmp(&rhs))
                .then_with(|| b_free.cmp(&a_free))
                .then_with(|| b.cap.cmp(&a.cap))
                .then_with(|| b.is_default.cmp(&a.is_default))
                .then_with(|| a.node.name.cmp(&b.node.name))
        });
        ready.into_iter().next().expect("non-empty").node
    };

    let selected_seed = nodes.seed_for(&selected).clone();
    Ok((selected, selected_seed, nodes.nested))
}

fn check_seed_root(seed: &Instance, kind: ProjectType) -> ApiResult<()> {
    let mut e = Errors::default();
    if let Some(root) = &seed.root {
        rules::check_root(&mut e, root, kind);
    }
    e.finish()
}

/// The node for a caller's restricted Instance: the first that can take it, the default's node first. No node's
/// `task_instances` or `task_slots` matter. When none can, the refusal is the first one's.
async fn caller_node(
    state: &AppState,
    p: &Project,
    kind: ProjectType,
) -> ApiResult<(db::Node, Instance, bool)> {
    let mut nodes = TaskNodes::read(p).await?;
    settled_seed(&nodes.seed).await?;
    check_seed_root(&nodes.seed, kind)?;
    nodes.replica_nodes.sort_by(|a, b| a.name.cmp(&b.name));
    let mut refused = None;
    for node in nodes.seed_node.iter().chain(&nodes.replica_nodes) {
        if !is_linux_app_dev(node) || (nodes.nested && node.is_linux_arm64()) {
            continue;
        }
        match caller_seed(state, &nodes, node).await {
            Ok(seed) => return Ok((node.clone(), seed, nodes.nested)),
            Err(error) => refused = refused.or(Some(error)),
        }
    }
    Err(refused.unwrap_or_else(|| {
        ApiError::conflict(
            orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE,
            format!(
                "No Linux app-dev node is available to host an Instance of project {}.",
                p.slug
            ),
        )
    }))
}

/// The seed that a caller's restricted Instance on `node` clones, when the node can take the Instance now.
async fn caller_seed(state: &AppState, nodes: &TaskNodes, node: &db::Node) -> ApiResult<Instance> {
    caller_node_ready(state, node, nodes.nested).await?;
    conn_address(node)?;
    let seed = seed_ready(state, nodes.seed_for(node).clone(), &node.name).await?;
    if cdb::free_port(&node.name, state.conn_ports)
        .await?
        .is_none()
    {
        return Err(conn_port_unavailable(state, node));
    }
    Ok(seed)
}

/// Refuses to start the create of a caller's restricted Instance on `node` while the node is offline, moves its Instances
/// away, could not activate its approved provider CLIs, or is not ready for a `nested` one.
async fn caller_node_ready(state: &AppState, node: &db::Node, nested: bool) -> ApiResult<()> {
    let unavailable = |why: &str| {
        ApiError::conflict(
            "instance.host_unavailable",
            format!("node {} {why}", node.name),
        )
    };
    if !state.presence.is_online(&node.name) {
        return Err(unavailable("is offline"));
    }
    crate::api::refuse_app_dev_relocation(&node.name).await?;
    if state.node_states.provider_clis_failed(&node.name) {
        return Err(unavailable("could not activate the approved provider CLIs"));
    }
    if nested {
        nested_ready(state, node)?;
    }
    Ok(())
}

fn conn_port_unavailable(state: &AppState, node: &db::Node) -> ApiError {
    ApiError::conflict(
        "conn.port_unavailable",
        format!(
            "node {} has no free Conn Server port in {}-{}",
            node.name, state.conn_ports.0, state.conn_ports.1
        ),
    )
}

/// What a copy that needs `needed` of Linux node `node`'s `task_slots` finds there.
async fn task_slots(node: &str, needed: usize) -> ApiResult<orbit_extension::TaskSlots> {
    Ok(orbit_extension::TaskSlots {
        used: crate::extensions::taken_linux_task_slots(node, None).await?,
        needed,
    })
}

/// Refuses `needed` more of `node`'s `task_slots` when they are not free (`429 instance.task_capacity_reached`). A node
/// without the setting has no ceiling.
pub(crate) async fn refuse_full_task_node(node: &db::Node, needed: usize) -> ApiResult<()> {
    let Some(cap) = node.settings.task_slots else {
        return Ok(());
    };
    let slots = task_slots(&node.name, needed).await?;
    if slots.fit(cap) {
        return Ok(());
    }
    Err(ApiError::new(
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
        format!(
            "Linux task node {} has {} of its {cap} task slots taken and {needed} more are needed.",
            node.name, slots.used
        ),
    ))
}

/// Makes a Linux task start wait while a deferred wake waits for `node`'s next free `task_slots`: the start would take them
/// again and again. The wake's admission or end wakes the start.
async fn refuse_reserved_task_node(node: &db::Node) -> ApiResult<()> {
    if !crate::extensions::linux_nodes_reserved_for_wakes()
        .await?
        .contains(&node.name)
    {
        return Ok(());
    }
    Err(ApiError::new(
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
        format!(
            "Linux task node {} keeps its next free task slots for a task wake that waits.",
            node.name
        ),
    ))
}

/// Makes a Linux task start wait while `node` takes no new work: an app-dev relocation empties it, or it could not
/// activate its approved provider CLIs, so a create there would fail. The end of either wakes the start.
async fn refuse_held_up_task_node(state: &AppState, node: &db::Node) -> ApiResult<()> {
    let waits = |message: String| {
        ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
            message,
        )
    };
    if db::role_relocation_running("app-dev", Some(&node.name)).await? {
        return Err(waits(format!(
            "An app-dev relocation moves the Instances of node {}; the start will wait until it ends.",
            node.name
        )));
    }
    if state.node_states.provider_clis_failed(&node.name) {
        return Err(waits(format!(
            "Node {} could not activate the approved provider CLIs; the start will wait until it does.",
            node.name
        )));
    }
    Ok(())
}

/// Enforces live readiness, `task_slots` capacity and the reservation of a deferred wake on the pinned node before retrying a `failed` Linux task Instance (`status::FAILED -> status::CREATING`). A copy already in
/// `creating` or `active` already holds its slot and replays without calling this.
async fn enforce_pinned_linux_task_capacity(
    state: &AppState,
    project: i64,
    node: &db::Node,
    nested: bool,
) -> ApiResult<()> {
    if !state.presence.is_online(&node.name) {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
            format!(
                "Pinned Linux task node {} is currently offline; the start will wait until it comes online.",
                node.name
            ),
        ));
    }
    if nested && nested_ready(state, node).is_err() {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED,
            format!(
                "Pinned Linux task node {} is not ready for nested-fleet Instances yet; the start will wait.",
                node.name
            ),
        ));
    }
    refuse_held_up_task_node(state, node).await?;
    refuse_full_task_node(node, db::nested_fleets::slot_weight(project).await?).await?;
    refuse_reserved_task_node(node).await
}

/// Linux bootstrap can use an SSH relay on a different machine. When the node has
/// its own tunnel address, only that address can serve its Instance listeners.
pub fn conn_address(node: &db::Node) -> ApiResult<std::net::Ipv4Addr> {
    if node.platform == "linux"
        && let Some(ip) = &node.wireguard_ip
    {
        return ip
            .parse::<std::net::Ipv4Addr>()
            .ok()
            .filter(std::net::Ipv4Addr::is_private)
            .ok_or_else(|| {
                ApiError::validation(
                    "node",
                    format!(
                        "node {} needs a private IPv4 WireGuard address to serve Instances",
                        node.name
                    ),
                )
            });
    }
    super::private_address(node)
}

/// Admits a macOS runner: its template name is valid, no Linux-only create field comes with it, its Project names the
/// `default_branch` the VM's checkout branches from (`422 validation.failed`), and its node is a macOS node that is
/// online (`409 instance.host_unavailable`). A macOS node needs no `app-dev` role.
fn check_runner(
    state: &AppState,
    c: &Create,
    runner: &orbit_extension::MacRunner,
    p: &Project,
    node: &db::Node,
) -> ApiResult<()> {
    if !orbit_extension::MacRunner::valid_template(&runner.vm_template.name) {
        return Err(ApiError::validation(
            "vm_template",
            "must be 1 to 64 ASCII letters, digits, `.`, `_` or `-`, not start with `-`, and be neither `.` nor `..`",
        ));
    }
    for (field, given) in [
        ("stage", c.stage_default),
        ("seed_archive", c.seed_archive.is_some()),
        ("databases", !c.databases.is_empty()),
        ("domain", c.domain.is_some()),
    ] {
        if given {
            return Err(ApiError::validation(
                field,
                "a macOS Instance clones a VM template and takes no stage, seed archive, databases or domain",
            ));
        }
    }
    if p.default_branch.as_deref().is_none_or(str::is_empty) {
        return Err(ApiError::validation(
            "project",
            "a macOS Instance branches from the Project's default_branch, and the Project has none",
        ));
    }
    if node.platform != "macos" || !state.presence.is_online(&node.name) {
        return Err(ApiError::conflict(
            "instance.host_unavailable",
            format!("node {} is not an online macOS node", node.name),
        ));
    }
    Ok(())
}

/// Resolve the original default even when the copy uses its local replica.
/// A default or staged default has no source.
async fn source_default(
    state: &AppState,
    p: &Project,
    node: &str,
    name: &str,
    stage_default: bool,
) -> ApiResult<Option<Instance>> {
    if stage_default {
        return Ok(None);
    }
    ready_default(state, p, node, name).await
}

/// A nested Instance's node: its settings name `nested_fleet`, it is online, and its latest report
/// shows them applied (the settings digest it reports is the Hub's, and its app-dev role
/// applied the steps those settings plan), so the node's nested project is there.
fn nested_ready(state: &AppState, node: &db::Node) -> ApiResult<()> {
    let unavailable = |why: &str| {
        ApiError::conflict(
            "instance.nested_fleet_unavailable",
            format!(
                "node {} does not host nested-fleet Instances: {why}",
                node.name
            ),
        )
    };
    if !node.settings.hosts_nested_fleet() {
        return Err(unavailable("its nested_fleet setting is off"));
    }
    if !state.presence.is_online(&node.name) {
        return Err(unavailable("it is offline"));
    }
    let report = state
        .node_states
        .latest(&node.name)
        .ok_or_else(|| unavailable("it has no state report"))?;
    if orbit_hub_core::converge::settings_applied(&report, node) {
        Ok(())
    } else {
        Err(unavailable(
            "it has not applied its nested_fleet setting; run node:converge",
        ))
    }
}

/// A native seed is interchangeable only at the same checked-out revision.
fn same_revision(primary: &Instance, build: &Instance) -> bool {
    primary.seed_commit == build.seed_commit
        && primary.seed_snapshot == build.seed_snapshot
        && same_configuration(primary, build)
}

fn same_configuration(primary: &Instance, build: &Instance) -> bool {
    primary.branch.is_some()
        && primary.branch == build.branch
        && primary.seed_commit.is_some()
        && primary.root == build.root
        && primary.php_version == build.php_version
        && primary.bun_version == build.bun_version
}

async fn ready_default(
    state: &AppState,
    p: &Project,
    node: &str,
    name: &str,
) -> ApiResult<Option<Instance>> {
    if name == DEFAULT {
        return Ok(None);
    }
    let d = idb::by_name(p.id, DEFAULT).await?.ok_or_else(|| {
        ApiError::conflict(
            "instance.default_missing",
            format!(
                "project {} has no default Instance; create it first",
                p.slug
            ),
        )
    })?;
    if p.kind == "laravel-app"
        && d.node != node
        && db::get_node(node)
            .await?
            .is_some_and(|n| n.is_linux_arm64())
        && let Some(arm) = idb::by_name(p.id, ARM_DEFAULT)
            .await?
            .filter(Instance::is_arm_default)
    {
        return seed_ready(state, arm, node).await.map(Some);
    }
    seed_ready(state, d, node).await.map(Some)
}

/// The Instance a retried create clones: the one its record names, whatever the Project's default is now (a promotion
/// may have renamed it `default-<id>`), held to the same seed rules as [`ready_default`]. None for an Instance that
/// clones nothing (a default, or a staged default).
async fn retry_source(
    state: &AppState,
    existing: &Instance,
    node: &str,
) -> ApiResult<Option<Instance>> {
    let Some(src) = existing.source_instance_id else {
        return Ok(None);
    };
    let d = idb::get(src).await?.ok_or_else(|| {
        ApiError::conflict(
            "instance.default_missing",
            format!("the Instance {src} this copy clones is gone"),
        )
    })?;
    seed_ready(state, d, node).await.map(Some)
}

/// A seed is settled when the active default has a snapshot and no outstanding deployment.
async fn settled_seed(d: &Instance) -> ApiResult<()> {
    let in_flight = |reason: &str, message: &str, more: Value| {
        let mut details =
            json!({"reason": reason, "instance_id": d.id, "seed_commit": d.seed_commit});
        if let (Value::Object(details), Value::Object(more)) = (&mut details, more) {
            details.extend(more);
        }
        ApiError::conflict("instance.default_seed_in_flight", message).with_details(details)
    };
    if d.status != status::ACTIVE || d.seed_snapshot.is_none() {
        return Err(in_flight(
            "seeding",
            "the default Instance has no seed yet; wait for its create to finish",
            Value::Null,
        ));
    }
    // Orbit's refusal: the seed is being retaken, so the snapshot this copy would take may go.
    if crate::operations::instances::busy(d.id, &[ops::DEPLOY]).await {
        return Err(in_flight(
            "refreshing",
            "The Project's default is retaking its seed in a deployment, or one waits to start; create the clone when that deployment ends.",
            Value::Null,
        ));
    }
    if let Some((reason, more)) =
        crate::operations::auto_deploy::seed_wait(d, &db::deployments::for_instance(d.id).await?)
    {
        let message = if reason == "refresh_failed" {
            format!(
                "The default's newest seed refresh (deployment {}) failed; the previous seed is kept. Fix the cause and deploy the default again (POST /api/v1/instances/{}/deploy); copies start once a deploy succeeds.",
                more["deployment_id"], d.id
            )
        } else {
            "The default's automatic deployment is bringing its seed up to the branch; create the clone once it has caught up.".to_owned()
        };
        return Err(in_flight(reason, &message, more));
    }
    Ok(())
}

async fn seed_ready(state: &AppState, d: Instance, node: &str) -> ApiResult<Instance> {
    if d.is_arm_default() {
        let primary = idb::by_name(d.project_id, DEFAULT).await?.ok_or_else(|| {
            ApiError::conflict(
                "instance.default_missing",
                "The primary default is missing.",
            )
        })?;
        settled_seed(&primary).await?;
        if !same_revision(&primary, &d) {
            return Err(ApiError::conflict(
                "instance.default_seed_in_flight",
                "The ARM64 build has not reached the current default commit.",
            ));
        }
    }
    settled_seed(&d).await?;
    if d.node != node {
        replicas::ready(state, &d, node).await?;
    }
    Ok(d)
}

/// A copy's `instance.create` holds its default's seed while it runs, so no deploy swaps the seed under it.
fn hold_seed(input: &mut Value, default: Option<&Instance>) {
    if let Some(d) = default {
        input["seed_instance_id"] = json!(d.id);
    }
}

async fn check_development_processes(project_id: i64) -> ApiResult<()> {
    let all = pdb::list_project_processes(project_id, None, 10_000).await?;
    if let Some(d) = all.iter().find(|d| {
        d.environments.iter().any(|e| e == DEVELOPMENT)
            && d.spec.get("runtime").and_then(Value::as_str) != Some("systemd")
    }) {
        return Err(ApiError::conflict(
            "process.target_unsupported",
            format!(
                "project process {} must use systemd in an Instance container",
                d.name
            ),
        ));
    }
    Ok(())
}

async fn check_create_databases_reachable(
    node_name: &str,
    databases: &[AttachDatabase],
) -> ApiResult<()> {
    for spec in databases {
        let d = ddb::get_database(&spec.slug)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("database {} not found", spec.slug)))?;
        if d.status != "active" {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("database {} is {}", d.slug, d.status),
            ));
        }
        let server = ddb::get_server_by_id(d.server_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("database {} has no server", d.slug)))?;
        if attach::server_address(
            node_name,
            &server.node,
            server.address.as_deref(),
            server.bridge_address.as_deref(),
        )
        .is_none()
        {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "database.network_unavailable",
                format!(
                    "database server {} records no address node {} can reach; run database:server:create again",
                    server.slug, node_name
                ),
            ));
        }
    }
    Ok(())
}

/// Records the create's Route for `domain` on `node` as `pending` (Orbit's `CreateRouteAction::ensureForInstance`, run on
/// every create and retry of an Instance that is not active), unless the Instance already holds one for it: a retry
/// after the failed Route was destroyed gets it again, so the Instance does not end active with a domain and `APP_URL`
/// but no Route. The domain passed [`crate::api::routes::assert_domain_available`]; another Route holding it is
/// `409 route.domain_conflict`.
async fn ensure_create_route(
    state: &AppState,
    instance_id: i64,
    node: &str,
    domain: &str,
    held: &[rdb::Route],
) -> ApiResult<()> {
    if let Some(route) = held.iter().find(|r| r.domain == domain) {
        if route.publication == "private" && route.status != "active" {
            crate::api::routes::guard_private_routing(node).await?;
        }
        return Ok(());
    }
    let route = NewRoute {
        domain: domain.to_owned(),
        publication: if crate::api::routes::private_domain(domain, &state.domain_suffix, node)
            .await?
        {
            "private"
        } else {
            "public"
        }
        .into(),
        node: node.to_owned(),
        instance_id: Some(instance_id),
        web_root: None,
        upstream: None,
    };
    crate::api::routes::guard_ingress_route_addition(node, &route.publication).await?;
    if route.publication == "private" {
        crate::api::routes::guard_private_routing(node).await?;
    }
    match rdb::insert(&route, Utc::now()).await? {
        Some(_) => Ok(()),
        None => Err(crate::api::routes::domain_conflict(domain)),
    }
}

enum CreateOutcome {
    Start(i64, db::Operation),
    Replay(i64, db::Operation),
}

/// Records the Instance as `creating` and starts instance.create. A retry of the same create returns the same
/// Instance/Operation (or retries a failed create on the same Instance) instead of failing with `instance.exists`.
async fn create(
    state: Inject<AppState>,
    Extension(caller): Extension<crate::access::Caller>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (_, operation) = match validate_restricted(&body)? {
        Some(restricted) => create_restricted(&state, &caller, &restricted).await?,
        None => create_instance(&state, validate_create(&body)?, None).await?,
    };
    Ok(accepted(operation))
}

/// Starts the create of a restricted Linux Instance without guest credentials, for a caller with Hub authority.
async fn create_restricted(
    state: &AppState,
    caller: &crate::access::Caller,
    c: &CreateRestricted<'_>,
) -> ApiResult<(i64, db::Operation)> {
    // The route asks for it too. This says that a wider route never widens this.
    if !crate::access::has_hub_authority(state, &caller.node).await? {
        return Err(ApiError::new(
            axum::http::StatusCode::FORBIDDEN,
            "node_access.required",
            "A restricted Instance needs access to the Hub itself.",
        ));
    }
    let project = pdb::get_project(c.project).await?.ok_or_else(|| {
        ApiError::validation("project", format!("project {} not found", c.project))
    })?;
    let name = match c.owner {
        RestrictedOwner::Run(run) => return schedule_runs::create(state, &project, run).await,
        RestrictedOwner::Caller(name) => name,
    };
    // A create of the same name again is a retry, which only its own caller may make.
    if let Some(existing) = idb::by_name(project.id, name).await? {
        let tasks = laravel::resolve::<dyn orbit_extension::task_groups::TaskGroups>().await?;
        if tasks.names_instance(name, existing.id).await?
            || db::schedules::workflow::names_instance(None, project.id, name, existing.id).await?
        {
            return Err(ApiError::conflict(
                "instance.placement_conflict",
                "The name belongs to the Instance of a task or a run.",
            ));
        }
    }
    let clone = orbit_extension::RestrictedClone {
        project: project.id,
        name: name.to_owned(),
        files: Vec::new(),
        runner: None,
        preview: false,
        elsewhere: None,
    };
    clone_restricted(state, RestrictedGuestOwner::Caller, clone).await
}

/// Starts the create of a restricted Instance for `owner`, or replays or retries the one it has under the name.
pub async fn clone_restricted(
    state: &AppState,
    owner: RestrictedGuestOwner,
    clone: orbit_extension::RestrictedClone,
) -> ApiResult<(i64, db::Operation)> {
    let project = pdb::get_project_by_id(clone.project)
        .await?
        .ok_or_else(|| ApiError::not_found("Project"))?;
    if !valid_name(&clone.name) {
        return Err(ApiError::validation(
            "name",
            "a restricted clone needs its own Instance name",
        ));
    }
    let guest = Some(Guest {
        owner,
        files: clone.files,
    });
    // A macOS runner clones its typed VMPal template on its own node; no default, seed or Linux role is involved.
    if let Some(runner) = clone.runner {
        if clone.preview {
            return Err(ApiError::validation(
                "runner",
                "a macOS runner takes no Linux preview",
            ));
        }
        let request = Create {
            project: project.slug,
            node: runner.node.clone(),
            name: clone.name,
            branch: None,
            root: None,
            domain: None,
            seed_archive: None,
            databases: Vec::new(),
            php_version: None,
            bun_version: None,
            stage_default: false,
            runner: Some(runner),
            elsewhere: None,
        };
        return create_instance(state, request, guest).await;
    }
    // The preview is the copy's own private Route under the configured suffix, named after its reserved name, so no
    // caller picks a public or foreign domain and every retry asks for the same one.
    let domain = clone
        .preview
        .then(|| format!("{}.{}", clone.name, state.domain_suffix));
    let request = Create {
        project: project.slug,
        // Resolved atomically inside `create_instance`'s transaction.
        node: String::new(),
        name: clone.name,
        branch: None,
        root: None,
        domain,
        seed_archive: None,
        databases: Vec::new(),
        php_version: None,
        bun_version: None,
        stage_default: false,
        runner: None,
        elsewhere: clone.elsewhere,
    };
    create_instance(state, request, guest).await
}

async fn create_instance(
    state: &AppState,
    c: Create,
    guest: Option<Guest>,
) -> ApiResult<(i64, db::Operation)> {
    let (owner, files) = match guest {
        Some(guest) => (Some(guest.owner), Some(guest.files)),
        None => (None, None),
    };
    if let Some(domain) = &c.domain {
        crate::api::routes::assert_domain_available(domain, &state.domain_suffix)?;
    }
    let outcome = Box::pin(crate::api::transaction(async || {
        let p = pdb::get_project(&c.project).await?.ok_or_else(|| {
            ApiError::validation("project", format!("project {} not found", c.project))
        })?;
        let kind: ProjectType = p.kind.parse().expect("stored type is valid");
        if !kind.has_repository() {
            return Err(ApiError::conflict(
                "project.repository_required",
                format!(
                    "project {} holds no repository, so it has no Instances",
                    p.slug
                ),
            ));
        }
        let name = resolve_name(&p, &c.name);
        if owner.is_some() && matches!(name.as_str(), DEFAULT | ARM_DEFAULT) {
            return Err(ApiError::validation(
                "name",
                "a restricted clone needs its own Instance name",
            ));
        }
        let recorded = recorded_placement(&p, &c, owner.is_some()).await?;
        // Core removes the copy on the node a start leaves before the start asks again; one found there is never replayed.
        if let Some(recorded) = &recorded
            && c.elsewhere.as_ref().is_some_and(|e| e.node == recorded.node)
        {
            return Err(ApiError::conflict(
                "instance.placement_conflict",
                "Instance placement is immutable.",
            ));
        }
        let linux_owner = owner.filter(|_| c.runner.is_none());
        let mut existing = idb::by_name(p.id, &name).await?;
        // A rolled-back capacity refusal can relinquish its name and ports for
        // a different Mac or a corrected template. Recheck inside admission before
        // replacing the record so a running VM or failed rollback stays pinned.
        if let (Some(copy), Some(runner), Some(_)) = (&existing, &c.runner, owner)
            && copy.status == status::FAILED
            && idb::guest_owner(copy.id).await? == owner
            && let Some(template) = idb::vm_template(copy.id).await?
            && (copy.node != runner.node || template != runner.vm_template.name)
            && idb::vm_create_refused(copy.id).await?
            && !crate::operations::instances::busy(copy.id, &ops::holding_kinds()).await
        {
            assert_retry(copy, &p, &copy.node, &c)?;
            idb::delete(copy.id).await?;
            existing = None;
        }
        if linux_owner.is_some()
            && recorded.is_none()
            && let Some(existing) = &existing
        {
            if existing.status == status::DESTROYING {
                return Err(ApiError::conflict(
                    "instance.removal_conflict",
                    format!("Instance [{}] is being removed.", existing.name),
                ));
            }
            return Err(ApiError::conflict(
                "instance.placement_conflict",
                "Instance placement is immutable.",
            ));
        }
        let (placed_request, selected_node, preselected_default, preselected_nested) =
            if let Some(owner) = linux_owner
                && recorded.is_none()
            {
                let (req, node, seed, nested) =
                    Box::pin(select_restricted_placement(state, &p, kind, &c, owner)).await?;
                (Some(req), Some(node), Some(seed), Some(nested))
            } else {
                (recorded, None, None, None)
            };
        let hub_placed = selected_node.is_some();
        let c = placed_request.as_ref().unwrap_or(&c);
        if selected_node.is_none()
            && let Some(r) = &c.root
        {
            let mut e = Errors::default();
            rules::check_root(&mut e, r, kind);
            e.finish()?;
        }
        let node = match selected_node {
            Some(node) => node,
            None => {
                let node = db::get_node(&c.node).await?.ok_or_else(|| {
                    ApiError::validation("node", format!("node {} not found", c.node))
                })?;
                if let Some(runner) = &c.runner {
                    check_runner(state, c, runner, &p, &node)?;
                } else if !node
                    .roles
                    .iter()
                    .any(|r| r.role == "app-dev" && r.status == "active")
                {
                    return Err(ApiError::conflict(
                        "instance.host_unavailable",
                        format!("node {} has no active app-dev role", node.name),
                    ));
                }
                node
            }
        };
        // A replay follows its record; a new Instance does not land on a node an app-dev relocation empties. The Hub's
        // own placement already passed over such a node.
        if c.runner.is_none() && existing.is_none() && !hub_placed {
            crate::api::refuse_app_dev_relocation(&node.name).await?;
        }
        let arm_build = name == ARM_DEFAULT;
        let mut inherited;
        let c = if arm_build {
            if !node.is_linux_arm64() || p.kind != "laravel-app" || c.stage_default || c.runner.is_some()
                || c.branch.is_some() || c.domain.is_some() || c.root.is_some() || c.php_version.is_some()
                || c.bun_version.is_some() || db::nested_fleets::get(p.id).await?.is_some()
                || existing.as_ref().is_some_and(|i| !i.is_arm_default())
            {
                return Err(ApiError::validation("name","default-aarch64 requires a plain Laravel app on Linux ARM64 and inherits the default branch and runtime."));
            }
            let primary = idb::by_name(p.id,DEFAULT).await?.ok_or_else(|| ApiError::conflict("instance.default_missing","Create the project's x86_64 default first."))?;
            if !db::get_node(&primary.node).await?.is_some_and(|n| is_linux_app_dev(&n) && !n.is_linux_arm64())
                || primary.branch.is_none() || primary.branch != p.default_branch
                || primary.seed_commit.as_deref().is_none_or(|sha| !valid_commit(sha))
            {
                return Err(ApiError::conflict("instance.placement_conflict","The x86_64 default must follow the project branch and runtime and have a seed commit."));
            }
            settled_seed(&primary).await?;
            inherited = c.clone();
            inherited.root = primary.root;
            inherited.php_version = primary.php_version;
            inherited.bun_version = primary.bun_version;
            &inherited
        } else {
            if node.is_linux_arm64() && (name == DEFAULT || c.stage_default || p.kind != "laravel-app") {
                return Err(ApiError::conflict("instance.placement_conflict","ARM64 app-dev nodes require a native web default or its copies."));
            }
            c
        };
        if c.seed_archive.is_some() && name != DEFAULT {
            return Err(ApiError::validation(
                "seed_archive",
                "only a Project's default comes from a seed archive",
            ));
        }
        // Nested-ness belongs to the Instance: a staged default, or a copy of a nested default. Plain Instances stay plain.
        if c.stage_default && name == DEFAULT {
            return Err(ApiError::validation(
                "name",
                "a staged default keeps its own name until it is promoted",
            ));
        }
        // A retry follows its record: its stage and nesting were fixed when it was made, whatever the default is now.
        let nested = if let Some(nested) = preselected_nested {
            nested
        } else if let Some(e) = &existing {
            let mark = db::nested_fleets::instance(e.id).await?;
            if c.stage_default != (mark == Some(true)) {
                return Err(ApiError::conflict(
                    "instance.placement_conflict",
                    "the Instance was made with another stage or nesting",
                ));
            }
            mark.is_some()
        } else if c.stage_default {
            if db::nested_fleets::get(p.id).await?.is_none() {
                return Err(ApiError::conflict(
                    "project.nested_fleet_required",
                    format!("project {} has no nested_fleet to stage a default with", p.slug),
                ));
            }
            if let Some(other) = db::nested_fleets::candidate(p.id).await? {
                return Err(ApiError::conflict(
                    "instance.default_candidate_exists",
                    format!("Instance {other} is already the Project's staged default; promote or destroy it first"),
                ));
            }
            true
        } else if c.runner.is_some() {
            // A macOS Instance clones a template, never a default, so no nested fleet is involved.
            false
        } else {
            match idb::by_name(p.id, DEFAULT).await? {
                Some(d) if name != DEFAULT => db::nested_fleets::instance(d.id).await?.is_some(),
                _ => false,
            }
        };
        // Only a create that starts work needs the node ready: a replay of a running or finished create does not.
        if nested && existing.is_none() && preselected_nested.is_none() {
            nested_ready(state, &node)?;
        }
        if c.stage_default && existing.is_none() && node.settings.nested_fleet_source.is_none() {
            return Err(ApiError::conflict(
                "instance.nested_fleet_source_missing",
                format!(
                    "node {} names no nested_fleet_source to stage a default from",
                    node.name
                ),
            ));
        }
        if c.domain.is_some() && !ops::serves_web(&p) {
            return Err(ApiError::validation(
                "domain",
                format!(
                    "project {} serves no web pages, so its Instances have no Route",
                    p.slug
                ),
            ));
        }
        // The checkout root `.` is no web root ([`ops::serves_web_at`]): send a web root of the Instance's own with a domain.
        if c.domain.is_some() && !ops::serves_web_at(&p.kind, c.root.as_deref().or(p.root.as_deref())) {
            return Err(ApiError::validation(
                "domain",
                "the Instance's root . is the checkout root, which serves no web pages; send a web root with the domain",
            ));
        }
        if let Some(existing) = existing {
            assert_retry(&existing, &p, &node.name, c)?;
            if idb::guest_owner(existing.id).await? != owner {
                return Err(ApiError::conflict(
                    "instance.placement_conflict",
                    "An Instance's guest credential restrictions and their owner are immutable.",
                ));
            }
            // A retry clones the template its Instance was made from.
            let template = c.runner.as_ref().map(|r| r.vm_template.name.as_str());
            if idb::vm_template(existing.id).await?.as_deref() != template {
                return Err(ApiError::conflict(
                    "instance.placement_conflict",
                    "An Instance's VM template is immutable.",
                ));
            }
            let mut input = json!({
                "instance_id": existing.id,
                "project": c.project,
                "name": existing.name,
                "seed_archive": c.seed_archive,
            });
            if !c.databases.is_empty() {
                input["databases"] = json!(c.databases);
            }
            if let Some(files) = &files {
                input["agent_home_files"] = json!(files);
            }
            if let Some(runner) = &c.runner {
                input["vm_template"] = json!(runner.vm_template);
            }
            // An open create is this copy's create, also while it waits for its node behind another Operation.
            if existing.status == status::CREATING
                && let Some(op) = db::latest_instance_operation(existing.id, ops::CREATE).await?
                && op.status.is_open()
            {
                return Ok(CreateOutcome::Replay(existing.id, op));
            }
            // The start spent its one other copy on this one. Only its own create may finish it.
            if c.elsewhere.is_some() && existing.status != status::ACTIVE {
                return Err(ApiError::conflict(
                    "instance.placement_conflict",
                    "The start's one other copy has no create left to wait for.",
                ));
            }
            match existing.status.as_str() {
                status::CREATING => {
                    if nested {
                        nested_ready(state, &node)?;
                    }
                    let source = retry_source(state, &existing, &node.name).await?;
                    hold_seed(&mut input, source.as_ref());
                    if c.runner.is_none() {
                        check_development_processes(p.id).await?;
                    }
                    check_create_databases_reachable(&node.name, &c.databases).await?;
                    let routes = rdb::for_instance(existing.id).await?;
                    if let Some(domain) = &c.domain {
                        ensure_create_route(state, existing.id, &existing.node, domain, &routes)
                            .await?;
                    }
                    let op = operations::record(&existing.node, ops::CREATE, input).await?;
                    return Ok(CreateOutcome::Start(existing.id, op));
                }
                status::ACTIVE => {
                    if let Some(op) =
                        db::latest_instance_operation(existing.id, ops::CREATE).await?
                        && op.status == db::Status::Succeeded
                    {
                        return Ok(CreateOutcome::Replay(existing.id, op));
                    }
                    let now = Utc::now();
                    let op = db::Operation {
                        id: uuid::Uuid::new_v4(),
                        node: existing.node.clone(),
                        kind: ops::CREATE.into(),
                        input,
                        status: db::Status::Succeeded,
                        result: Some(json!({"instance_id": existing.id, "already_active": true})),
                        error: None,
                        error_code: None,
                        created_at: now,
                        finished_at: Some(now),
                    };
                    db::insert_operation(&op).await?;
                    return Ok(CreateOutcome::Replay(existing.id, op));
                }
                _ => {
                    if crate::operations::instances::busy(existing.id, &ops::holding_kinds()).await
                    {
                        return Err(ApiError::conflict(
                            "operation.target_busy",
                            format!("instance {} is busy", existing.id),
                        ));
                    }
                    let source = retry_source(state, &existing, &node.name).await?;
                    match linux_owner {
                        Some(owner) if owner.is_task() => {
                            enforce_pinned_linux_task_capacity(state, p.id, &node, nested).await?;
                        }
                        Some(_) => caller_node_ready(state, &node, nested).await?,
                        None if nested => nested_ready(state, &node)?,
                        None => {}
                    }
                    hold_seed(&mut input, source.as_ref());
                    if c.runner.is_none() {
                        check_development_processes(p.id).await?;
                    }
                    check_create_databases_reachable(&node.name, &c.databases).await?;
                    let routes = rdb::for_instance(existing.id).await?;
                    let now = Utc::now();
                    idb::set_status(existing.id, status::CREATING, now).await?;
                    if let Some(domain) = &c.domain {
                        ensure_create_route(state, existing.id, &existing.node, domain, &routes)
                            .await?;
                    }
                    for r in routes {
                        if r.status == "failed" {
                            rdb::set_status(r.id, "pending", now).await?;
                        }
                    }
                    let op = operations::record(&existing.node, ops::CREATE, input).await?;
                    return Ok(CreateOutcome::Start(existing.id, op));
                }
            }
        }
        // A macOS Instance clones its template, so there is no default to copy and no systemd Process to check.
        let default = if arm_build {
            check_development_processes(p.id).await?;
            None
        } else if c.runner.is_some() {
            None
        } else if let Some(default) = preselected_default {
            check_development_processes(p.id).await?;
            Some(default)
        } else {
            let default = source_default(state, &p, &node.name, &name, c.stage_default).await?;
            check_development_processes(p.id).await?;
            default
        };
        check_create_databases_reachable(&node.name, &c.databases).await?;
        let new = NewInstance {
            project_id: p.id,
            node: node.name.clone(),
            worker_node: None,
            // The default follows the Project's default branch (the origin's, when the Project names none); a copy
            // its own branch, named after it unless the create names one, as in Orbit.
            branch: match (&c.branch, name == DEFAULT || arm_build || c.stage_default) {
                (Some(b), _) => Some(b.clone()),
                (None, true) => p.default_branch.clone(),
                (None, false) => Some(name.clone()),
            },
            name,
            root: c.root.clone(),
            domain: c.domain.clone(),
            source_instance_id: default.as_ref().map(|d| d.id),
            environment: environment(
                &p,
                c.domain.as_deref(),
                default.as_ref(),
                c.seed_archive.is_some(),
            )?,
        };
        // The Instance and its Route's domain are reserved together (Orbit's admission reserves the Route); the Route
        // goes live once the Instance serves.
        let instance = idb::insert(&new, Utc::now()).await?;
        if nested {
            db::nested_fleets::mark(instance.id, c.stage_default).await?;
        }
        if c.php_version.is_some() || c.bun_version.is_some() {
            idb::set_runtime(
                instance.id,
                c.php_version.as_deref(),
                c.bun_version.as_deref(),
                Utc::now(),
            )
            .await?;
        }
        if let Some(owner) = owner {
            idb::restrict_guest(instance.id, owner).await?;
        }
        if let Some(runner) = &c.runner {
            idb::set_vm_template(instance.id, &runner.vm_template.name).await?;
        }
        // Its Conn Server's node port is reserved with it, as Orbit's admission reserves the upstream port.
        let address = conn_address(&node)?;
        if cdb::reserve(
            instance.id,
            &node.name,
            &address.to_string(),
            state.conn_ports,
            Utc::now(),
        )
        .await?
        .is_none()
        {
            return Err(conn_port_unavailable(state, &node));
        }
        // A macOS VM also gets a second node port from the same range, for its guest's Remote Control.
        if c.runner.is_some()
            && cdb::reserve_remote_control(instance.id, state.conn_ports, Utc::now())
                .await?
                .is_none()
        {
            return Err(ApiError::conflict(
                "conn.port_unavailable",
                format!(
                    "node {} has no free Remote Control port in {}-{}",
                    node.name, state.conn_ports.0, state.conn_ports.1
                ),
            ));
        }
        if let Some(domain) = &c.domain {
            ensure_create_route(state, instance.id, &instance.node, domain, &[]).await?;
        }
        let mut input = json!({
            "instance_id": instance.id,
            "project": c.project,
            "name": instance.name,
            "seed_archive": c.seed_archive,
        });
        if !c.databases.is_empty() {
            input["databases"] = json!(c.databases);
        }
        if let Some(files) = &files {
            input["agent_home_files"] = json!(files);
        }
        if let Some(runner) = &c.runner {
            input["vm_template"] = json!(runner.vm_template);
        }
        hold_seed(&mut input, default.as_ref());
        let op = operations::record(&instance.node, ops::CREATE, input).await?;
        // The caller spends its one other copy with this admission, or neither happens.
        if let Some(elsewhere) = &c.elsewhere {
            (elsewhere.admitted)().await?;
        }
        Ok(CreateOutcome::Start(instance.id, op))
    }))
    .await?;
    let archive = c.seed_archive.clone();
    let databases = c.databases.clone();
    match outcome {
        CreateOutcome::Start(id, op) => {
            operations::run(state, op.clone(), move |s| async move {
                ops::create(s, id, archive, databases, files).await
            });
            Ok((id, op))
        }
        CreateOutcome::Replay(id, op) => Ok((id, op)),
    }
}

// ---- list and show ----

#[derive(Deserialize)]
struct ListQuery {
    project: Option<String>,
    node: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Instances in id order. The cursor holds the last id.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q
        .cursor
        .as_deref()
        .map(|c| {
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))
        })
        .transpose()?;
    let project = match &q.project {
        None => None,
        Some(slug) => Some(
            pdb::get_project(slug)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("project {slug} not found")))?,
        ),
    };
    let filter = idb::Filter {
        project_id: project.as_ref().map(|p| p.id),
        node: q.node.as_deref(),
        after,
    };
    let mut rows = idb::list(&filter, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|i| encode_cursor(&i.id.to_string()))
    } else {
        None
    };
    let mut items = Vec::with_capacity(rows.len());
    for i in rows {
        let p = project_of(&i).await?;
        items.push(full_view(i, &p).await?);
    }
    Ok(page(items, next))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(record(&id).await?))
}

async fn record(id: &str) -> ApiResult<Value> {
    let i = find(id).await?;
    let p = project_of(&i).await?;
    full_view(i, &p).await
}

/// Whether `i` is a copy of its own, neither production nor any of the Project's defaults (`nested` is `Some(true)` for a
/// staged one, `previous` for one a promotion replaced).
fn is_copy(i: &Instance, nested: Option<bool>, previous: bool) -> bool {
    !i.is_production() && !i.is_default() && nested != Some(true) && !previous
}

/// [`view`] with the Instance's Conn environment, task classification (`is_task`, `purpose`), and
/// its nested-fleet standing: whether it runs a nested fleet, is the Project's staged default, or
/// is the default the Project's last promotion replaced.
async fn full_view(i: Instance, p: &Project) -> ApiResult<Value> {
    let conn = cdb::get(i.id).await?;
    let nested = db::nested_fleets::instance(i.id).await?;
    let previous = db::nested_fleets::previous_default(p.id).await? == Some(i.id);
    let is_task = is_copy(&i, nested, previous)
        && idb::guest_owner(i.id)
            .await?
            .is_some_and(RestrictedGuestOwner::is_task);
    let purpose = if i.is_production() {
        "production"
    } else if i.has_own_seed() || nested == Some(true) || previous {
        "default"
    } else if is_task {
        "task"
    } else {
        "feature"
    };
    let mut out = view(i, p, conn);
    out["is_task"] = json!(is_task);
    out["purpose"] = json!(purpose);
    out["nested"] = json!(nested.is_some());
    out["staged_default"] = json!(nested == Some(true));
    out["previous_default"] = json!(previous);
    Ok(out)
}

// ---- destroy ----

/// Starts instance.destroy. Refuses while another Operation runs on the Instance, and for a default that still has
/// copies (Orbit's `instance.default_has_copies`).
async fn destroy(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let id = find(&id).await?.id;
    let operation = destroy_instance(&state, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Instance"))?;
    Ok(accepted(operation))
}

pub async fn destroy_instance(state: &AppState, id: i64) -> ApiResult<Option<db::Operation>> {
    if idb::get(id).await?.is_none() {
        return Ok(None);
    }
    wait_for_processes(state, id).await?;
    let operation = crate::api::transaction(async || {
        let Some(i) = idb::get(id).await? else {
            return Ok(None);
        };
        if idb::clone_candidate(i.id).await? {
            return Err(ApiError::conflict(
                "instance.clone_in_progress",
                format!("instance {} is the candidate of a running clone", i.id),
            ));
        }
        if i.status == status::CREATING
            || i.status == status::DESTROYING
            || crate::operations::instances::busy(i.id, &ops::busy_kinds()).await
        {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("instance {} is {}", i.id, i.status),
            ));
        }
        // Also a default a promotion replaced: its copies still start from its seed.
        if !i.is_production() && idb::copies(i.id).await? > 0 {
            return Err(ApiError::conflict(
                "instance.default_has_copies",
                "destroy the Instances copied from this default first",
            ));
        }
        if rdb::for_instance(i.id).await?.iter().any(|route| {
            route.publication == "private" && matches!(route.status.as_str(), "active" | "removing")
        }) {
            crate::api::routes::guard_private_routing(&i.node).await?;
        }
        // A stopped VM can be removed directly. Teardown steps would implicitly boot it.
        if i.power == idb::power::ASLEEP
            && !i.is_production()
            && !crate::db::steps::teardown_steps(i.project_id)
                .await?
                .is_empty()
        {
            operations::power::guard_external_wake(i.id).await?;
        }
        idb::set_status(i.id, status::DESTROYING, Utc::now()).await?;
        let mut destroy_input = json!({"instance_id": i.id});
        if let Some(worker) = &i.worker_node {
            destroy_input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, ops::DESTROY, destroy_input).await?;
        Ok(Some(op))
    })
    .await?;
    if let Some(op) = &operation {
        // Nothing may reach a model through the Instance from here on, however long the destroy waits or its Routes take
        // to go. A caller that hangs up stops neither.
        let access_ended = laravel::task::spawn(crate::extensions::instance_removal_changed(id));
        operations::run(state, op.clone(), move |s| async move {
            if let Err(error) = access_ended.await {
                tracing::error!(%error, instance_id = id, "Instance removal hooks stopped");
            }
            ops::destroy(s, id).await
        });
    }
    Ok(operation)
}

/// Orbit's Process admission lock from the Instance's side: a change of the Instance waits up to 30 s while a change of
/// one of its Processes or Schedules runs. Then the transaction that records the change checks [`ops::busy_kinds`] and
/// answers its own busy code (`operation.target_busy`, or `instance.lifecycle_busy`) when the change still runs.
pub async fn wait_for_processes(state: &AppState, instance_id: i64) -> ApiResult<()> {
    let mut kinds =
        Vec::with_capacity(operations::kind::PROCESS.len() + operations::schedules::ALL.len());
    kinds.extend(operations::kind::PROCESS);
    kinds.extend(operations::schedules::ALL);
    ops::wait_until_free(state, instance_id, &kinds, state.process_admission_wait).await;
    Ok(())
}

// ---- deploy ----

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployBody {
    commit: Option<Value>,
}

/// A full commit id: 40 (or 64) lowercase hex digits.
pub(crate) fn valid_commit(c: &str) -> bool {
    matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Starts a manual deploy of a production or development default Instance at `commit` or the branch head.
async fn deploy(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let b: DeployBody = crate::api::optional_json(&body)?;
    let commit = match &b.commit {
        None | Some(Value::Null) => None,
        Some(Value::String(c)) if valid_commit(c) => Some(c.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "commit",
                "must be a full lowercase hex commit id",
            ));
        }
    };
    wait_for_processes(&state, find(&id).await?.id).await?;
    // The busy check and the record share one transaction, so two deploys cannot both pass the check.
    let (id, op, commit) = crate::api::transaction(async || {
        let i = find(&id).await?;
        let commit = if i.is_arm_default() && db::get_node(&i.node).await?.is_some_and(|n| n.is_linux_arm64()) {
            let primary = idb::by_name(i.project_id, DEFAULT).await?.ok_or_else(|| ApiError::conflict("instance.default_missing", "The primary default is missing."))?;
            settled_seed(&primary).await?;
            if !same_configuration(&primary,&i)
                || primary.seed_commit.as_deref().is_none_or(|sha| !valid_commit(sha))
                || (commit.is_some() && commit != primary.seed_commit)
            {
                return Err(ApiError::conflict("instance.placement_conflict","Deploy the primary default first. The ARM64 build follows its branch, runtime and commit."));
            }
            primary.seed_commit
        } else if i.supports_deploy() {
            commit
        } else {
            return Err(ApiError::conflict(
                "instance.deploy_unsupported",
                "only a Project's default and production Instances deploy; other Instances copy the default's seed",
            ));
        };
        if i.status != status::ACTIVE || crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("instance {} is {} or busy", i.id, i.status),
            ));
        }
        let p = project_of(&i).await?;
        if p.repository_url.is_none() {
            return Err(ApiError::conflict(
                "project.repository_required",
                format!("project {} holds no repository", p.slug),
            ));
        }
        let manual = crate::db::deployments::origin::MANUAL;
        // Copies are cloning the default's seed: the deploy queues and holds the default, so no later copy starts,
        // and the default's automatic deployment worker starts it when the last copy ends.
        let op = if i.has_own_seed() && ops::seed_held(&state, i.id) {
            ops::record_seed_waiting_deploy(&i, commit.as_deref(), manual).await?
        } else {
            ops::record_deploy(&i, commit.as_deref(), manual).await?
        };
        Ok((i.id, op,commit))
    })
    .await?;
    if !ops::waits_for_seed(&op) {
        let manual = crate::db::deployments::origin::MANUAL;
        operations::run(&state, op.clone(), move |s| {
            ops::deploy(s, id, commit, manual.to_owned())
        });
    }
    Ok(accepted(op))
}

#[cfg(test)]
pub mod tests;

#[cfg(test)]
mod strict_path_tests;

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod schedule_run_tests;

#[cfg(test)]
mod macos_runner_tests;
