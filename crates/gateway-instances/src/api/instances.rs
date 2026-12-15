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
mod logs;
mod mailpit;
pub mod node_services;
pub mod power;
mod production;
mod promote;
mod rename;
pub mod replicas;
pub mod setup;
pub use orbit_gateway_projects::api::projects::setup_steps;
pub use orbit_gateway_projects::api::projects::teardown_steps;
mod transfer;

use std::io::Read as _;

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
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
        instances::{self as idb, DEFAULT, Instance, NewInstance, status},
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
    route.get("instance:show", "/instances/{instance}", show);
    route.delete("instance:destroy", "/instances/{instance}", destroy);
    route.post("instance:deploy", "/instances/{instance}/deploy", deploy);
    route.post(
        "instance:setup",
        "/instances/{instance}/setup",
        setup::start,
    );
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
        "web_port": ops::serves_web(p).then_some(8080),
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
}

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
    /// A restricted copy's default, as its caller read it: the create clones only this Instance.
    source: Option<i64>,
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
        source: None,
    })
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
    let branch_matches = match (&c.branch, existing.name == DEFAULT || c.stage_default) {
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

/// A nested Instance's node: its settings name `nested_fleet`, and its newest fresh report shows them applied (the
/// settings digest it reports is the Gateway's, and its app-dev role applied the steps those settings plan), so the
/// node's nested project is there.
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
    let report = state
        .node_states
        .fresh(&node.name, Utc::now())
        .ok_or_else(|| unavailable("it has no fresh state report"))?;
    let app_dev = report.roles.get("app-dev");
    let applied = report.role_settings.as_deref() == Some(node.settings.digest().as_str())
        && app_dev.is_some_and(|r| r.applied.as_deref() == Some(r.planned.as_str()));
    if applied {
        Ok(())
    } else {
        Err(unavailable(
            "it has not applied its nested_fleet setting; run node:converge",
        ))
    }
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
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (_, operation) = create_instance(&state, validate_create(&body)?, None).await?;
    Ok(accepted(operation))
}

pub async fn clone_restricted(
    state: &AppState,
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
    // A macOS runner clones its typed VMPal template on its own node; no default, seed or Linux role is involved.
    if let Some(runner) = clone.runner {
        if clone.placement.is_some() || clone.preview {
            return Err(ApiError::validation(
                "runner",
                "a macOS runner takes no Linux placement or preview",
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
            source: None,
        };
        return create_instance(state, request, Some(clone.files)).await;
    }
    let seed = idb::by_name(project.id, DEFAULT).await?.ok_or_else(|| {
        ApiError::conflict(
            "instance.default_missing",
            "The Project has no default Instance.",
        )
    })?;
    if let Some(placement) = &clone.placement {
        check_source(&seed, placement.source)?;
    }
    // The preview is the copy's own private Route under the configured suffix, named after its reserved name, so no
    // caller picks a public or foreign domain and every retry asks for the same one.
    let domain = clone
        .preview
        .then(|| format!("{}.{}", clone.name, state.domain_suffix));
    let source = clone.placement.as_ref().map(|placement| placement.source);
    let request = Create {
        project: project.slug,
        node: clone
            .placement
            .map_or(seed.node, |placement| placement.node),
        name: clone.name,
        branch: None,
        root: seed.root,
        domain,
        seed_archive: None,
        databases: Vec::new(),
        // A restricted clone runs its default's minors.
        php_version: seed.php_version,
        bun_version: seed.bun_version,
        stage_default: false,
        runner: None,
        source,
    };
    create_instance(state, request, Some(clone.files)).await
}

/// A copy recorded against default `source` clones only that Instance: once a promotion made another Instance the
/// Project's default, it is refused rather than moved to the new default.
fn check_source(default: &Instance, source: i64) -> ApiResult<()> {
    if default.id == source {
        return Ok(());
    }
    Err(ApiError::conflict(
        "instance.default_changed",
        format!(
            "The Project's default is now Instance {}, not the recorded source Instance {source}.",
            default.id
        ),
    )
    .with_details(json!({"instance_id": default.id, "source_instance_id": source})))
}

async fn create_instance(
    state: &AppState,
    c: Create,
    files: Option<Vec<orbit_proto::instance::AgentHomeFile>>,
) -> ApiResult<(i64, db::Operation)> {
    if let Some(domain) = &c.domain {
        crate::api::routes::assert_domain_available(domain, &state.domain_suffix)?;
    }
    let outcome = crate::api::transaction(async || {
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
        if let Some(r) = &c.root {
            let mut e = Errors::default();
            rules::check_root(&mut e, r, kind);
            e.finish()?;
        }
        let node = db::get_node(&c.node)
            .await?
            .ok_or_else(|| ApiError::validation("node", format!("node {} not found", c.node)))?;
        if let Some(runner) = &c.runner {
            check_runner(state, &c, runner, &p, &node)?;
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
        let name = resolve_name(&p, &c.name);
        if files.is_some() && name == DEFAULT {
            return Err(ApiError::validation(
                "name",
                "a restricted clone needs its own Instance name",
            ));
        }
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
        let existing = idb::by_name(p.id, &name).await?;
        // A retry follows its record: its stage and nesting were fixed when it was made, whatever the default is now.
        let nested = if let Some(e) = &existing {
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
        if nested && existing.is_none() {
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
        if let Some(existing) = existing {
            assert_retry(&existing, &p, &node.name, &c)?;
            if idb::restricted_guest(existing.id).await? != files.is_some() {
                return Err(ApiError::conflict(
                    "instance.placement_conflict",
                    "An Instance's guest credential restrictions are immutable.",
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
            match existing.status.as_str() {
                status::CREATING => {
                    if let Some(op) =
                        db::latest_instance_operation(existing.id, ops::CREATE).await?
                        && op.status == db::Status::Running
                    {
                        return Ok(CreateOutcome::Replay(existing.id, op));
                    }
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
        let default = if c.runner.is_some() {
            None
        } else {
            let default = source_default(state, &p, &node.name, &name, c.stage_default).await?;
            if let (Some(source), Some(d)) = (c.source, &default) {
                check_source(d, source)?;
            }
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
            branch: match (&c.branch, name == DEFAULT || c.stage_default) {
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
        if files.is_some() {
            idb::restrict_guest(instance.id).await?;
        }
        if let Some(runner) = &c.runner {
            idb::set_vm_template(instance.id, &runner.vm_template.name).await?;
        }
        // Its Conn Server's node port is reserved with it, as Orbit's admission reserves the T3 port.
        let address = super::private_address(&node)?;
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
            return Err(ApiError::conflict(
                "conn.port_unavailable",
                format!(
                    "node {} has no free Conn Server port in {}-{}",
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
        Ok(CreateOutcome::Start(instance.id, op))
    })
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

/// [`view`] with the Instance's Conn environment and its nested-fleet standing: whether it runs a nested fleet, is the
/// Project's staged default, or is the default the Project's last promotion replaced.
async fn full_view(i: Instance, p: &Project) -> ApiResult<Value> {
    let conn = cdb::get(i.id).await?;
    let nested = db::nested_fleets::instance(i.id).await?;
    let previous = db::nested_fleets::previous_default(p.id).await? == Some(i.id);
    let mut out = view(i, p, conn);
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
        idb::set_status(i.id, status::DESTROYING, Utc::now()).await?;
        let op = operations::record(&i.node, ops::DESTROY, json!({"instance_id": i.id})).await?;
        Ok(Some(op))
    })
    .await?;
    if let Some(op) = &operation {
        operations::run(state, op.clone(), move |s| async move {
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
fn valid_commit(c: &str) -> bool {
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
    let (id, op) = crate::api::transaction(async || {
        let i = find(&id).await?;
        if !i.supports_deploy() {
            return Err(ApiError::conflict(
                "instance.deploy_unsupported",
                "only a Project's default and production Instances deploy; other Instances copy the default's seed",
            ));
        }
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
        let op = if i.is_default() && ops::seed_held(&state, i.id) {
            ops::record_seed_waiting_deploy(&i, commit.as_deref(), manual).await?
        } else {
            ops::record_deploy(&i, commit.as_deref(), manual).await?
        };
        Ok((i.id, op))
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
mod lifecycle_tests;

#[cfg(test)]
mod macos_runner_tests;
