//! Production Instances: `instance:clone` (`POST /instances/{candidate}/clone`) and `instance:rollback`
//! (`POST /instances/{instance}/rollback`). `instance:deploy` and `instance:destroy` take a production Instance as they
//! take a development one.
//!
//! As in Orbit, a production Instance comes from a development candidate: the clone records it on an app-prod node with
//! its rendered `.env` and its Route, and its node makes the shared volume. Its first release is the first deploy's
//! candidate, built at the commit the clone took.

use axum::{
    Extension, Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_hub_core::state::{AutoDeployWakeReason, wake_auto_deploy_after_commit};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, NewInstance, ProjectType, accepted, find, idb, laravel_key, project_of,
    rdb, status, valid_name,
};
use crate::{
    AppState,
    access::{Caller, Scope},
    db::{
        self,
        instances::{DEFAULT, Instance},
        projects::Project,
    },
    operations::{self, production as ops},
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.post("instance:clone", "/instances/{instance}/clone", clone);
    route.post(
        "instance:rollback",
        "/instances/{instance}/rollback",
        rollback,
    );
    route.get(
        "instance:release:list",
        "/instances/{instance}/releases",
        releases,
    );
    route.patch("instance:update", "/instances/{instance}", update);
}

/// The Instance's effective shared paths: its own list, or the Project type's default.
pub(super) fn shared_paths(i: &Instance, p: &Project) -> Vec<String> {
    i.shared_paths.clone().unwrap_or_else(|| {
        let app = super::ops::application(i, p);
        let relative = app
            .strip_prefix(super::ops::WORKSPACE)
            .map(|r| r.trim_start_matches('/'))
            .unwrap_or_default();
        ops::default_shared_paths(p, relative)
    })
}

/// `instance:release:list`: the releases a production Instance retains, from the Hub's records: the verified live
/// first, then old. A Project's default deploys in place and retains none; any other development Instance is refused.
async fn releases(Path(id): Path<String>) -> ApiResult {
    let i = find(&id).await?;
    if !(i.is_production() && i.status == status::ACTIVE) && !i.is_default() {
        return Err(ApiError::conflict(
            "deployment.identity_invalid",
            format!(
                "instance {} is neither an active production Instance nor a default",
                i.id
            ),
        ));
    }
    let short = |c: &str| c.get(..12).unwrap_or(c).to_owned();
    let mut releases = Vec::new();
    if i.is_production() {
        if let Some(live) = &i.release_live {
            releases.push(json!({"release": short(live), "commit": live, "selected": true}));
        }
        if let Some(old) = &i.release_old {
            releases.push(json!({"release": short(old), "commit": old, "selected": false}));
        }
    }
    Ok(super::data(json!({
        "releases": releases,
        "selected_release": i.release_live.as_deref().map(short),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    branch: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    shared_paths: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    never_sleep: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    metrics: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    php_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    bun_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    worker_node: Option<Value>,
}

/// A member that may be `null`: absent stays `None`, `null` becomes `Some(Value::Null)`.
pub(super) fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// A Git branch name Orbit accepts: at most 255 bytes, shared with the agent via
/// [`orbit_proto::is_valid_branch`].
fn valid_branch(b: &str) -> bool {
    orbit_proto::is_valid_branch(b)
}

/// Orbit's shared path rules: at most 32 distinct, non-overlapping directory paths of at most 255 bytes relative to the
/// repository root, of components of ASCII letters, digits, `.`, `_` and `-` that do not start with a dot, and not under
/// `releases`, `current`, `env` or `database.sqlite`.
fn check_shared_paths(paths: &[String]) -> Result<(), ApiError> {
    let bad = |p: &String| {
        p.is_empty()
            || p.len() > 255
            || p.ends_with('/')
            || p.split('/').any(|c| {
                c.is_empty()
                    || c.starts_with('.')
                    || !c
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            || matches!(
                p.split('/').next(),
                Some("releases" | "current" | "env" | "database.sqlite")
            )
    };
    let overlaps = |a: &String, b: &String| {
        a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
    };
    if paths.len() > 32
        || paths.iter().any(bad)
        || paths
            .iter()
            .enumerate()
            .any(|(n, a)| paths[..n].iter().any(|b| overlaps(a, b)))
    {
        return Err(ApiError::validation(
            "shared_paths",
            "the deployment configuration is invalid",
        ));
    }
    Ok(())
}

/// Verifies `name` names an existing, non-removing node with an active `app-prod` role.
async fn validate_production_node(field: &str, name: &str) -> ApiResult<db::Node> {
    let n = db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::validation(field, format!("node {name} not found")))?;
    if db::node_removal::claimed(&n.name).await? {
        return Err(ApiError::conflict(
            "node.removing",
            format!("node {} is being removed", n.name),
        ));
    }
    if !n
        .roles
        .iter()
        .any(|r| r.role == "app-prod" && r.status == "active")
    {
        return Err(ApiError::conflict(
            "instance.host_unavailable",
            format!("node {} has no active app-prod role", n.name),
        ));
    }
    Ok(n)
}

/// `instance:update`: a production Instance's deployment branch, shared paths and optional worker node, any Instance's
/// idle sleep exemption, `FrankenPHP` metrics setting, and PHP and Bun minor overrides (`null` takes the Project's
/// runtime defaults). Touches no node:
/// a production Instance and a Project's default take new minors with their next deploy, which first converges the node
/// to serve them.
async fn update(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> ApiResult {
    let Json(b) = body?;
    if b.branch.is_none()
        && b.shared_paths.is_none()
        && b.never_sleep.is_none()
        && b.metrics.is_none()
        && b.php_version.is_none()
        && b.bun_version.is_none()
        && b.worker_node.is_none()
    {
        return Err(ApiError::validation(
            "body",
            "provide branch, shared_paths, never_sleep, metrics, php_version, bun_version or worker_node",
        ));
    }
    let mut e = super::Errors::default();
    let php = e.runtime_minor("php_version", orbit_proto::runtimes::php(), &b.php_version);
    let bun = e.runtime_minor("bun_version", orbit_proto::runtimes::bun(), &b.bun_version);
    e.finish()?;
    let branch = match &b.branch {
        None => None,
        Some(Value::String(s)) if valid_branch(s) => Some(s.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "branch",
                "the deployment configuration is invalid",
            ));
        }
    };
    let shared = match &b.shared_paths {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => {
            let list: Vec<String> = serde_json::from_value(v.clone()).map_err(|_| {
                ApiError::validation("shared_paths", "the deployment configuration is invalid")
            })?;
            check_shared_paths(&list)?;
            Some(Some(list))
        }
    };
    let boolean_override = |field, value| match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Bool(value)) => Ok(Some(Some(value))),
        Some(_) => Err(ApiError::validation(field, "must be a boolean or null")),
    };
    let never_sleep = boolean_override("never_sleep", b.never_sleep)?;
    let metrics = boolean_override("metrics", b.metrics)?;
    let worker_node = match &b.worker_node {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if crate::api::valid_node_name(s) => Some(Some(s.clone())),
        Some(_) => {
            return Err(ApiError::validation(
                "worker_node",
                "must be a valid node name or null",
            ));
        }
    };
    crate::api::transaction(async move || {
        let i = find(&id).await?;
        if branch.is_some() || shared.is_some() {
            super::deploy_steps::production_deployable(&i)?;
            let branch = branch.or_else(|| i.deployment_branch.clone());
            let shared = shared.unwrap_or_else(|| i.shared_paths.clone());
            idb::set_deployment(i.id, branch.as_deref(), shared.as_deref(), Utc::now()).await?;
            if i.auto_deploy.enabled
                && branch.as_deref().or(i.branch.as_deref()) != i.deployment_branch()
            {
                wake_auto_deploy_after_commit(i.id, AutoDeployWakeReason::PolicyChanged).await?;
            }
        }
        if let Some(requested_worker) = worker_node {
            super::deploy_steps::production_deployable(&i)?;
            if i.release_live.is_some() {
                return Err(ApiError::conflict(
                    "instance.worker_node_locked",
                    "worker_node cannot be changed after a release is live",
                ));
            }
            let normalized = requested_worker.filter(|w| w != &i.node);
            // A move of Reverb gives the worker another listener, and the answer is about the node that got the order.
            if normalized != i.worker_node
                && crate::db::websockets::target(i.id).await?.is_some()
                && crate::db::role_relocation_running("websocket", None).await?
            {
                return Err(ApiError::conflict(
                    "operation.target_busy",
                    "The websocket role is being relocated.",
                ));
            }
            if let Some(worker) = normalized.as_deref() {
                crate::api::require_access(&state, &caller, &Scope::Nodes(&[worker])).await?;
                validate_production_node("worker_node", worker).await?;
                crate::api::refuse_app_prod_relocation(worker).await?;
            }
            // The record alone makes the worker a consumer of everything that the Instance attaches, and nothing here can wait.
            if let Some(worker) = normalized.as_deref().filter(|_| normalized != i.worker_node) {
                for node in operations::attach::serving_nodes(&i, worker, &state.domain_suffix).await? {
                    if crate::db::firewall::becomes_strict(&node).await? {
                        return Err(ApiError::conflict(
                            "operation.target_busy",
                            format!(
                                "node {node}, which the Instance uses, is being switched to strict firewall access; retry after that ends"
                            ),
                        ));
                    }
                }
            }
            idb::set_worker_node(i.id, normalized.as_deref(), Utc::now()).await?;
        }
        if let Some(value) = never_sleep {
            idb::set_never_sleep(i.id, value, Utc::now()).await?;
        }
        if let Some(value) = metrics {
            idb::set_metrics(i.id, value, Utc::now()).await?;
        }
        if php.is_some() || bun.is_some() {
            let php = php.unwrap_or_else(|| i.php_version.clone());
            let bun = bun.unwrap_or_else(|| i.bun_version.clone());
            idb::set_runtime(i.id, php.as_deref(), bun.as_deref(), Utc::now()).await?;
        }
        let i = idb::get(i.id).await?.expect("the Instance exists");
        let p = project_of(&i).await?;
        let conn = crate::db::conn::get(i.id).await?;
        Ok(super::data(super::view(i, &p, conn)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CloneBody {
    node: Option<Value>,
    name: Option<Value>,
    domain: Option<Value>,
    #[serde(default)]
    worker_node: Option<Value>,
}

/// Orbit's production `.env` render: the Project's name, `production`, debug off, the Route's URL, and for a Laravel
/// app its own new `APP_KEY`. Secrets: never shown or logged.
fn environment(p: &Project, domain: &str) -> ApiResult<Map<String, Value>> {
    let mut env = Map::new();
    env.insert("APP_NAME".into(), json!(p.name));
    env.insert("APP_ENV".into(), json!(ops::PRODUCTION));
    env.insert("APP_DEBUG".into(), json!("false"));
    env.insert("APP_URL".into(), json!(format!("https://{domain}")));
    if p.kind == ProjectType::LaravelApp.as_str() {
        env.insert("APP_KEY".into(), json!(laravel_key()?));
    }
    Ok(env)
}

fn text<'a>(e: &mut super::Errors, key: &str, v: &'a Option<Value>) -> Option<&'a str> {
    e.required_str(key, v)
}

/// Records the production Instance as `creating`, with its Route reserved, and starts instance.clone.
async fn clone(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(candidate): Path<String>,
    body: Result<Json<CloneBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let mut e = super::Errors::default();
    let node = text(&mut e, "node", &body.node).map(str::to_owned);
    let name = text(&mut e, "name", &body.name).map(str::to_owned);
    let domain = text(&mut e, "domain", &body.domain).and_then(|d| {
        let normalized = crate::api::routes::normalize_domain(d);
        if normalized.is_none() {
            e.add(
                "domain",
                "must be a hostname of at least two labels (letters, digits and -), with no wildcards, at most 253",
            );
        }
        normalized
    });
    let worker_node = match &body.worker_node {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if crate::api::valid_node_name(s) => Some(s.clone()),
        Some(_) => {
            e.add("worker_node", "must be a valid node name");
            None
        }
    };
    if let Some(n) = &name
        && (!valid_name(n) || n == DEFAULT)
    {
        e.add(
            "name",
            "must be 1 to 63 lowercase letters, digits or inner hyphens, and not default",
        );
    }
    e.finish()?;
    let (node, name, domain) = (
        node.expect("validated"),
        name.expect("validated"),
        domain.expect("validated"),
    );
    let worker_node = worker_node.filter(|w| w != &node);
    crate::api::routes::assert_domain_available(&domain, &state.domain_suffix)?;
    let (instance, op) = crate::api::transaction(async || {
        let c = find(&candidate).await?;
        let mut scope_nodes = vec![c.node.as_str(), node.as_str()];
        if let Some(worker) = worker_node.as_deref() {
            scope_nodes.push(worker);
        }
        crate::api::require_access(&state, &caller, &Scope::Nodes(&scope_nodes)).await?;
        if c.is_production() || c.status != status::ACTIVE || c.container.is_none() {
            return Err(ApiError::conflict(
                "instance.candidate_unavailable",
                format!("instance {} is not an active development Instance", c.id),
            ));
        }
        // The clone reads the candidate's workspace and wakes it: no other change of the candidate may run beside it.
        if crate::operations::instances::busy(c.id, &super::ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                format!("instance {} is busy with another operation", c.id),
            ));
        }
        let p = project_of(&c).await?;
        if !super::ops::serves_web(&p) {
            return Err(ApiError::conflict(
                "instance.candidate_unavailable",
                format!(
                    "project {} serves no web pages, so it has no production Instance",
                    p.slug
                ),
            ));
        }
        // A production release serves the candidate's web root: the checkout root `.` is none.
        if !super::ops::instance_serves_web(&c, &p) {
            return Err(ApiError::conflict(
                "instance.candidate_unavailable",
                format!(
                    "instance {} has no web root (its root is the checkout root .), so it has no production Instance",
                    c.id
                ),
            ));
        }
        let n = validate_production_node("node", &node).await?;
        crate::api::refuse_app_prod_relocation(&n.name).await?;
        if let Some(worker) = worker_node.as_deref() {
            validate_production_node("worker_node", worker).await?;
            crate::api::refuse_app_prod_relocation(worker).await?;
        }
        if idb::production_on(p.id, &n.name).await?.is_some() {
            return Err(ApiError::conflict(
                "instance.production_exists",
                format!(
                    "project {} already has a production Instance on {}",
                    p.slug, n.name
                ),
            ));
        }
        if idb::by_name(p.id, &name).await?.is_some() {
            return Err(ApiError::conflict(
                "instance.exists",
                format!("project {} already has an Instance {name}", p.slug),
            ));
        }
        let i = idb::insert(
            &NewInstance {
                project_id: p.id,
                node: n.name.clone(),
                worker_node: worker_node.clone(),
                name: name.clone(),
                branch: c.branch.clone(),
                root: c.root.clone(),
                domain: Some(domain.clone()),
                source_instance_id: None,
                environment: environment(&p, &domain)?,
            },
            Utc::now(),
        )
        .await?;
        // The release runs the minors its candidate runs.
        if c.php_version.is_some() || c.bun_version.is_some() {
            idb::set_runtime(
                i.id,
                c.php_version.as_deref(),
                c.bun_version.as_deref(),
                Utc::now(),
            )
            .await?;
        }
        // The candidate's recorded commit until the clone reads its workspace.
        let commit = c.starting_commit.clone().unwrap_or_default();
        idb::set_production(
            i.id,
            c.id,
            c.branch.as_deref().unwrap_or_default(),
            &commit,
            Utc::now(),
        )
        .await?;
        let route = rdb::NewRoute {
            domain: domain.clone(),
            publication:
                if crate::api::routes::private_domain(&domain, &state.domain_suffix, &node).await? {
                    "private"
                } else {
                    "public"
                }
                .into(),
            node: n.name.clone(),
            instance_id: Some(i.id),
            web_root: None,
            upstream: None,
        };
        crate::api::routes::guard_ingress_route_addition(&route.node, &route.publication).await?;
        if route.publication == "private" {
            crate::api::routes::guard_private_routing(&route.node).await?;
        }
        if rdb::insert(&route, Utc::now()).await?.is_none() {
            return Err(crate::api::routes::domain_conflict(&domain));
        }
        // The candidate holds until the clone ends: its lock map hold and idb::clone_candidate match this id.
        let mut input = json!({
            "instance_id": i.id,
            "candidate_instance_id": c.id,
            "candidate_node": c.node,
            "name": i.name,
        });
        if let Some(worker) = &i.worker_node {
            input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, ops::CLONE, input).await?;
        Ok((i, op))
    })
    .await?;
    let id = instance.id;
    operations::run(&state, op.clone(), move |s| async move {
        ops::clone(s, id).await
    });
    Ok(accepted(op))
}

/// Starts instance.rollback of a production Instance with a retained release.
async fn rollback(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    super::wait_for_processes(&state, find(&id).await?.id).await?;
    // The queued deploy can only claim its job on the other side of this transaction.
    let (id, op) = crate::api::transaction(async || {
        let i = find(&id).await?;
        if !i.is_production() {
            return Err(ApiError::conflict(
                "instance.rollback_unsupported",
                "only a production Instance rolls back",
            ));
        }
        let queued = db::queued_deploy(i.id).await?;
        let running = state.locks.operation_holding(
            &crate::operations::instances::instance_key(i.id),
            &crate::operations::instances::busy_kinds(),
            queued.as_ref().map(|op| op.id),
        );
        if i.status != status::ACTIVE || running.is_some() {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("instance {} is {} or busy", i.id, i.status),
            ));
        }
        if i.release_old.is_none() {
            return Err(ApiError::conflict(
                "rollback.release_not_retained",
                format!("instance {} has no retained release", i.id),
            ));
        }
        let mut rollback_input = json!({"instance_id": i.id});
        if let Some(worker) = &i.worker_node {
            rollback_input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, ops::ROLLBACK, rollback_input).await?;
        let now = op.created_at;
        let operation = op.id.to_string();
        crate::db::deployments::open_rollback(
            &crate::db::deployments::Start {
                instance_id: i.id,
                operation: &operation,
                kind: crate::db::deployments::kind::ROLLBACK,
                origin: crate::db::deployments::origin::MANUAL,
                branch: i.deployment_branch(),
                commit: i.release_old.as_deref(),
                from_commit: i.release_live.as_deref(),
            },
            now,
        )
        .await?;
        // The end of the queued deploy counts, so it comes last.
        if let Some(mut queued) = queued {
            queued.status = db::Status::Cancelled;
            queued.error_code = Some("operation.superseded".into());
            queued.error = Some(format!(
                "operation.superseded: superseded by rollback {}",
                op.id
            ));
            queued.result = Some(json!({"superseded_by": op.id, "cancel_requested": true}));
            queued.finished_at = Some(now);
            db::finish_operation_in_tx(&queued).await?;
        }
        Ok((i.id, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| ops::rollback(s, id));
    Ok(accepted(op))
}

#[cfg(test)]
mod rule_tests {
    use super::*;

    #[test]
    fn branches_follow_git() {
        for ok in [
            "main",
            "release/2026",
            "release/2.0+lts",
            "dependabot/npm_and_yarn/@types/node-20",
            "feat-x_1",
        ] {
            assert!(valid_branch(ok), "{ok}");
        }
        for bad in [
            "", "HEAD", "-x", "a..b", "a b", "a~1", "x.lock", "x.LOCK", "a/.b", "a//b", "@", "a:b",
            "a\\b",
        ] {
            assert!(!valid_branch(bad), "{bad:?}");
        }
        assert!(!valid_branch(&"b".repeat(256)));
    }

    #[test]
    fn shared_paths_follow_orbit() {
        let ok =
            |v: &[&str]| check_shared_paths(&v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert!(ok(&["storage", "var/uploads"]).is_ok());
        assert!(ok(&[]).is_ok());
        for bad in [
            &["storage/"][..],
            &[".env"],
            &["releases/x"],
            &["env"],
            &["a b"],
            &["storage", "storage/app"],
            &["x", "x"],
            &["a//b"],
            &["über"],
        ] {
            assert!(ok(bad).is_err(), "{bad:?}");
        }
        let many: Vec<String> = (0..33).map(|n| format!("d{n}")).collect();
        assert!(check_shared_paths(&many).is_err());
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "production/release_tests.rs"]
mod release_tests;

#[cfg(test)]
#[path = "production/split_tests.rs"]
mod split_tests;
