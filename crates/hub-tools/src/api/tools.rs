//! The Tool family: optional packages the Hub manages per node, the signed apt repositories
//! they come from, and the agent Tool every node has. Ported from Orbit's `routes/api/tool.php`,
//! its requests (`StoreToolRequest`, `UpdateToolRequest`, `AdoptToolRequest`,
//! `AptRepositoryRules`) and `StartToolOperationAction`'s admission; Tool versions live only in the
//! database, so Orbit's `tool:mode` and `tool:mode:set` are gone.
//!
//! Writes answer 202 with an Operation and hold the node, as a converge does, so one change runs
//! on a node at a time. `tool:scan` and `tool:manager:list` ask the agent directly. A repository
//! login is a secret: it is stored encrypted, sent only to the agent, and never shown or put in an
//! Operation.

use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use orbit_extension::{Host, advisory_findings::AdvisoryFindings};
use orbit_proto::{
    action,
    state::{NodeState, PROTECTED, ROLE_OWNED, covers},
    tool_pins,
    version::{Constraint, normalize_debian},
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState,
    access::{self, Caller, Scope},
    db::{
        self,
        tools::{self as tdb, AptRepository, NewTool, Release, Tool},
    },
    locks::Claim,
    operations::{self, tools as jobs},
};

mod preferences;
mod search;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("tool:list", "/tools", list);
    route.get("tool:search", "/tools/search", search::search);
    route.get("tool:preferences", "/tool-preferences", preferences::get);
    route.put(
        "tool:preferences-set",
        "/tool-preferences",
        preferences::put,
    );
    route.delete(
        "tool:preferences-reset",
        "/tool-preferences",
        preferences::reset,
    );
    route.post("tool:install", "/tools", install);
    route.post("tool:adopt", "/tools/adopt", adopt);
    route.get("tool:show", "/tools/{tool}", show);
    route.patch("tool:pin", "/tools/{tool}", pin);
    route.post("tool:update", "/tools/{tool}/update", update);
    route.delete("tool:remove", "/tools/{tool}", remove);
    route.post("tool:converge", "/nodes/{node}/tools/converge", converge);
    route.get("tool:scan", "/tool-inventory", scan);
    route.get("tool:manager:list", "/tool-managers", manager_list);
    route.get(
        "tool:apt-repository-list",
        "/apt-repositories",
        repository_list,
    );
    route.post(
        "tool:apt-repository-add",
        "/apt-repositories",
        repository_add,
    );
    route.get(
        "tool:apt-repository-show",
        "/apt-repositories/{repository}",
        repository_show,
    );
    route.delete(
        "tool:apt-repository-remove",
        "/apt-repositories/{repository}",
        repository_remove,
    );
}

// ---- views ----

fn view(t: &Tool) -> Value {
    json!({
        "id": t.id,
        "node": t.node,
        "manager": t.manager,
        "package": t.package,
        "display_name": t.display_name,
        "status": t.status,
        "installed_version": t.installed_version,
        "available_version": t.available_version,
        "needs_quit": t.needs_quit,
        "updates_checked_at": t.updates_checked_at,
        "failed_operation": t.failed_operation,
        "error_code": t.error_code,
        "repository": t.repository,
        "desired_version": t.desired_version,
        "version_constraint": t.version_constraint,
        "release": t.release,
        "owned": t.owned,
        "core": t.is_core(),
        "pinned": t.pinned,
        "managed": t.managed,
        "observation": t.observation,
        "created_at": t.created_at,
        "updated_at": t.updated_at,
    })
}

fn repository_view(r: &AptRepository) -> Value {
    json!({
        "id": r.id,
        "node": r.node,
        "name": r.name,
        "definition": r.definition,
        "status": r.status,
        "error_code": r.error_code,
        "tool_count": r.tool_count,
        "created_at": r.created_at,
        "updated_at": r.updated_at,
    })
}

// ---- rules ----

fn refuse(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::conflict(code, message)
}

fn invalid(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

/// Whether `platform` is an iOS or iPadOS operator device eligible for declarative `orbit` apps.
fn is_ios_platform(platform: &str) -> bool {
    matches!(platform, "ios" | "ipados")
}

/// Ported from Orbit's `ToolNodeEligibility::allows()`: Linux and macOS nodes with a managed host
/// address may carry Tools; operator devices such as iPadOS are refused (`tool.node_unmanaged`).
fn check_node_eligible(node: &db::Node) -> ApiResult<()> {
    if !node.agent
        || !matches!(node.platform.as_str(), "linux" | "macos")
        || node.host.trim().is_empty()
    {
        return Err(refuse(
            "tool.node_unmanaged",
            format!(
                "node {} ({}) is not eligible for managed Tools",
                node.name, node.platform
            ),
        ));
    }
    Ok(())
}

/// Checks node eligibility (`tool.node_unmanaged`) and whether `manager` supports `node`'s platform
/// (`tool.manager_unsupported`). `apt` and `release` run on Linux; `orbit` (and deprecated alias
/// `agent` for `orbit-agent`) runs on Linux and macOS; `brew`, `brew-cask`, `mas`, `composer`,
/// `bun`, `vp`, `uv`, `cargo`, `pnpm`, and `npm` run on macOS.
fn check_manager(node: &db::Node, manager: &str) -> ApiResult<()> {
    check_node_eligible(node)?;
    let supported = match manager {
        "apt" | "release" => node.platform == "linux",
        tdb::ORBIT_MANAGER | tdb::AGENT_MANAGER => {
            matches!(node.platform.as_str(), "linux" | "macos")
        }
        "brew" | "brew-cask" | "mas" | "composer" | "bun" | "vp" | "uv" | "cargo" | "pnpm"
        | "npm" => node.platform == "macos",
        _ => false,
    };
    if !supported {
        return Err(invalid(
            "tool.manager_unsupported",
            format!(
                "Orbit writes no {manager} packages on node {} ({}); apt and release run on Linux; orbit runs on Linux and macOS; brew, brew-cask, mas, composer, bun, vp, uv, cargo, pnpm and npm run on macOS",
                node.name, node.platform
            ),
        ));
    }
    Ok(())
}

/// Normalizes the deprecated `"agent"` manager alias to `"orbit"` when paired with `"orbit-agent"`.
fn normalize_manager(manager: &str, package: &str) -> String {
    if manager == tdb::AGENT_MANAGER && package == tdb::AGENT_PACKAGE {
        tdb::ORBIT_MANAGER.to_owned()
    } else {
        manager.to_owned()
    }
}

/// Ported from Orbit's `StartToolOperationAction::$retryable`: which Tool states may be retried by
/// which verb (`install`, `update`, `remove`, `adopt`). Any other combination refuses with
/// `tool.state_invalid`.
fn retryable(tool: &Tool, verb: &str) -> bool {
    if tool.is_removing() {
        return tool.withdrawn() && verb == "remove";
    }
    if tool.is_core() && tool.status == "failed" {
        return matches!(verb, "install" | "update");
    }
    let allowed = match tool.status.as_str() {
        "installed" => true,
        "installing" => verb != "update",
        "failed" => {
            verb == "adopt" || verb == "remove" || tool.failed_operation.as_deref() == Some(verb)
        }
        _ => false,
    };
    allowed && (verb != "update" || tool.owned)
}

fn check_retryable(tool: &Tool, verb: &str) -> ApiResult<()> {
    if retryable(tool, verb) {
        Ok(())
    } else {
        Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot {} in this state",
                tool.id, tool.status, verb
            ),
        ))
    }
}

/// Whether the online node's latest report observed after `after` confirms `tool`'s package is gone.
fn observed_absent_after(state: &AppState, tool: &Tool, after: DateTime<Utc>) -> bool {
    state.presence.is_online(&tool.node)
        && state
            .node_states
            .latest(&tool.node)
            .filter(|s| s.observed_at > after)
            .is_some_and(|s| {
                s.tools
                    .get(&tool.manager)
                    .is_some_and(|pkgs| !pkgs.contains_key(&tool.package))
            })
}

/// Ported from Orbit's `StartToolOperationAction::unsettledRemoval`: a removal that is still in
/// flight (`status == "removing"` or an open `tool.remove` Operation) or whose sent order timed
/// out without a later observation that proves the package is gone. Returns whether to
/// relinquish ownership after a timeout so a retry leaves any replacement package alone.
async fn check_removal_settled(state: &AppState, tool: &Tool) -> ApiResult<bool> {
    let timed_out = tool.withdrawn() && tool.error_code.as_deref() == Some("operation.timed_out");
    if tool.status == "removing"
        || timed_out && !observed_absent_after(state, tool, tool.updated_at)
        || tdb::has_open_removal(tool.id).await?
    {
        return Err(refuse(
            "tool.removal_unsettled",
            format!(
                "tool {} has an unsettled removal; wait for the node to confirm its state",
                tool.id
            ),
        ));
    }
    Ok(timed_out)
}

/// A repository-backed adoption needs matching public source and signing-key evidence.
fn repository_matches(observed: &NodeState, prefix: &str, repo: &AptRepository) -> bool {
    use sha2::{Digest, Sha256};
    use std::path::Path;

    let Ok(source) = serde_json::from_value::<Definition>(repo.definition.clone()) else {
        return false;
    };
    let Some(actual) = observed.apt_repositories.get(&repo.name) else {
        return false;
    };
    let keyring = format!("/etc/apt/keyrings/{prefix}-{}.gpg", repo.name);
    let expected = orbit_proto::apt_repository::sources(
        &source.uris,
        &source.suites,
        &source.components,
        source.architectures.as_deref().unwrap_or_default(),
        Path::new(&keyring),
    );
    actual.sources_sha256 == format!("{:x}", Sha256::digest(expected.as_bytes()))
        && actual.primary_fingerprint == source.signing_key.fingerprint
}

pub use crate::validation::process::valid_package;

/// An apt version: printable, no spaces, at most 255 bytes.
fn valid_apt_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= 255 && !v.bytes().any(|b| b < 33 || b == 127)
}

/// A release or agent version: it names a folder on the node.
fn valid_release_version(v: &str) -> bool {
    (1..=64).contains(&v.len())
        && v.starts_with(|c: char| c.is_ascii_alphanumeric())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        && v != "current"
}

/// An `https` URL without a login, spaces, query or fragment.
fn valid_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    url.len() <= 2048
        && !host.is_empty()
        && !host.contains('@')
        && !url.contains(|c: char| c.is_whitespace() || c == '?' || c == '#')
}

/// An agent pin may also name the configured Hub origin's own agent-asset download, with its
/// `platform` query. Any other host admits no query.
fn valid_agent_url(url: &str) -> bool {
    valid_https(url)
        || (url.len() <= 2048
            && !url.contains(char::is_whitespace)
            && orbit_hub_core::release_assets::is_own_pin_url(url))
}

fn check_release(release: &Release, core: bool) -> ApiResult<()> {
    let bad = |what: &str| Err(invalid("tool.release_invalid", format!("release: {what}")));
    if core && !valid_agent_url(&release.url) {
        return bad(
            "url must be https, without a login, query or fragment, or a Hub agent-asset download",
        );
    }
    if !core && !valid_https(&release.url) {
        return bad("url must be https, without a login, query or fragment");
    }
    if release.sha256.len() != 64
        || !release
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return bad("sha256 must be 64 lowercase hex characters");
    }
    let source = std::path::Path::new(&release.source);
    if release.source.is_empty()
        || release.source.len() > 255
        || release.source.contains(['\n', '\0', '\\'])
        || !source
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return bad("source must be a relative path inside the tarball");
    }
    match &release.unit {
        Some(_) if core => bad("unit must be left out: the agent restarts its own unit"),
        Some(unit)
            if !unit.ends_with(".service")
                || unit.len() > 128
                || unit.starts_with('-')
                || !unit
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b)) =>
        {
            bad("unit must be a systemd .service name")
        }
        _ => Ok(()),
    }
}

/// Checks a Tool's version and pin for its manager.
fn check_pin(
    manager: &str,
    package: &str,
    desired_version: Option<&str>,
    release: Option<&Release>,
) -> ApiResult<()> {
    match manager {
        "apt" | "brew" | "brew-cask" | "mas" | "composer" | "bun" | "vp" | "uv" | "cargo"
        | "pnpm" | "npm" => {
            if release.is_some() {
                return Err(invalid(
                    "tool.package_invalid",
                    "release is for the release and orbit managers",
                ));
            }
            if desired_version.is_some_and(|v| !valid_apt_version(v)) {
                return Err(invalid("tool.package_invalid", "desired_version"));
            }
            if manager != "apt"
                && let Some(version) = desired_version
            {
                if !tool_pins::macos_pins_exact_version(manager) {
                    return Err(invalid(
                        "tool.package_invalid",
                        format!(
                            "desired_version: {manager} does not install an exact version on macOS; pin npm, pnpm, bun or vp packages only"
                        ),
                    ));
                }
                if !tool_pins::valid_exact_version(version) {
                    return Err(invalid(
                        "tool.package_invalid",
                        "desired_version must be an exact version: 1 to 64 letters, digits, ., _, + or -, starting with a letter or digit",
                    ));
                }
            }
            Ok(())
        }
        _ => {
            let core = tdb::is_core_tool(manager, package);
            match (desired_version, release) {
                (Some(v), Some(r)) if valid_release_version(v) => check_release(r, core),
                (Some(_), Some(_)) => Err(invalid(
                    "tool.release_invalid",
                    "desired_version must be 1 to 64 letters, digits, ., _, + or -, starting with a letter or digit",
                )),
                _ => Err(invalid(
                    "tool.release_invalid",
                    "a release Tool needs an exact desired_version and a release {url, sha256, source}",
                )),
            }
        }
    }
}

/// Enforces platform and architecture rules for core `orbit-agent` Tool pins:
/// - on Linux, Hub agent-asset pins and manifest platforms must match the node's architecture
///   ([`jobs::verify_linux_agent_pin`]);
/// - on macOS, pins must pass verified retained signed Darwin Agent validation
///   ([`jobs::verify_darwin_pin`]).
async fn check_agent_pin(
    state: &AppState,
    node: &db::Node,
    manager: &str,
    package: &str,
    desired_version: Option<&str>,
    release: Option<&Release>,
) -> ApiResult<()> {
    if !tdb::is_core_tool(manager, package) {
        return Ok(());
    }
    match node.platform.as_str() {
        "linux" => jobs::verify_linux_agent_pin(node, release),
        "macos" => {
            jobs::verify_darwin_pin(state, desired_version, release).await?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Checks a Tool's constraint (Orbit's `ToolDefinitionResolver::validate`): apt only, a valid range, and an exact version
/// inside it.
fn check_constraint(
    manager: &str,
    constraint: Option<&str>,
    desired_version: Option<&str>,
) -> ApiResult<Option<Constraint>> {
    let Some(raw) = constraint else {
        return Ok(None);
    };
    if manager != "apt" {
        return Err(invalid(
            "tool.constraint_invalid",
            "only an apt Tool takes a version_constraint; a release Tool installs its pinned version",
        ));
    }
    let c = Constraint::parse(raw).map_err(|e| {
        invalid(
            "tool.constraint_invalid",
            format!("version_constraint: {e}"),
        )
    })?;
    if let Some(v) = desired_version
        && !normalize_debian(v).is_some_and(|n| c.allows(&n))
    {
        return Err(invalid(
            "tool.version_constraint_blocked",
            format!("desired_version {v} is outside the constraint {raw}"),
        ));
    }
    Ok(Some(c))
}

/// A new constraint on an existing Tool must be the one it has (Orbit's `tool.constraint_conflict`); the answer is the
/// constraint the Tool keeps.
fn kept_constraint<'a>(
    existing: Option<&'a Tool>,
    asked: Option<&'a str>,
) -> ApiResult<Option<&'a str>> {
    let had = existing.and_then(|t| t.version_constraint.as_deref());
    match (had, asked) {
        (Some(had), Some(asked)) if had != asked => Err(refuse(
            "tool.constraint_conflict",
            format!("the Tool already has the constraint {had}"),
        )),
        _ => Ok(asked.or(had)),
    }
}

/// The refusal code for a write to `package` on `node`, when the node's agent reports it reserved: a package a node role
/// installs or one the host needs (`tool.package_role_owned`, `tool.package_protected`).
fn reserved_code(state: &AppState, node: &str, manager: &str, package: &str) -> Option<String> {
    if manager != "apt" {
        return None;
    }
    state
        .node_states
        .newest(node)
        .and_then(|(observed, _)| observed.reserved.get(package).cloned())
}

/// Refuses a Tool write to a reserved package.
fn check_reserved(state: &AppState, node: &str, manager: &str, package: &str) -> ApiResult<()> {
    let (code, owner) = match reserved_code(state, node, manager, package) {
        None => return Ok(()),
        Some(code) if code == PROTECTED => (PROTECTED, "the host needs it"),
        Some(_) => (ROLE_OWNED, "a node role installs it"),
    };
    Err(refuse(
        code,
        format!("{package} is reserved on node {node}: {owner}; Tools never write it"),
    ))
}

/// A repository name: lowercase words joined by `-`, at most 63, not `caddy` or `php`.
fn valid_repository_name(name: &str) -> bool {
    let words_ok = name.split('-').all(|w| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && words_ok
        && !matches!(name, "caddy" | "php")
}

/// The node's ready repository named `name`, for an apt Tool.
async fn usable_repository(node: &str, manager: &str, name: &str) -> ApiResult<AptRepository> {
    if manager != "apt" {
        return Err(invalid(
            "tool.repository_invalid",
            "only apt Tools come from an apt repository",
        ));
    }
    let repo = tdb::find_repository(node, name).await?.ok_or_else(|| {
        invalid(
            "tool.repository_missing",
            format!(
                "node {node} has no apt repository {name}; add it with tool:apt-repository-add"
            ),
        )
    })?;
    if repo.status != "ready" {
        return Err(refuse(
            "tool.repository_not_ready",
            format!(
                "apt repository {name} is {}; add it again to publish it",
                repo.status
            ),
        ));
    }
    Ok(repo)
}

/// A JSON object body with only known fields. A refusal never quotes the body ([`crate::api::secret_json`]).
fn body<T: for<'de> Deserialize<'de>>(bytes: &Bytes) -> ApiResult<T> {
    crate::api::secret_json(bytes)
}

/// A field that may be absent (`None`), `null` (`Some(None)`) or set.
fn double<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn id(raw: &str, what: &str) -> ApiResult<i64> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::validation(what, "must be a positive integer"))
}

/// The Tool a write names. A package that was only observed is none: install or adopt it first.
async fn find_tool(raw: &str) -> ApiResult<Tool> {
    let tool = find_record(raw).await?;
    if !tool.managed {
        return Err(ApiError::not_found(format!(
            "{} {} on node {} is only observed; install or adopt it first",
            tool.manager, tool.package, tool.node
        )));
    }
    Ok(tool)
}

/// The Tool or the observed package a read names.
async fn find_record(raw: &str) -> ApiResult<Tool> {
    let id = id(raw, "tool")?;
    tdb::get_any(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("tool {id} not found")))
}

async fn require_node(name: &str) -> ApiResult<db::Node> {
    db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

/// Discovery errors reach HTTP and MCP clients. Never quote a pasted selector.
async fn discovery_node(name: &str) -> ApiResult<db::Node> {
    let node = db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found("node not found"))?;
    check_node_eligible(&node).map_err(|_| {
        refuse(
            "tool.node_unmanaged",
            "node is not eligible for managed Tools",
        )
    })?;
    Ok(node)
}

async fn hold(state: &AppState, node: &str) -> ApiResult<Claim> {
    let id = db::node_ids::require(node).await?;
    state.locks.try_claim_nodes([id]).map_err(|_| {
        ApiError::conflict("node.busy", format!("another Operation holds node {node}"))
    })
}

async fn ensure_tool_node_available(state: &AppState, node: &str) -> ApiResult<()> {
    let id = db::node_ids::require(node).await?;
    if state.locks.has_node_claim(id) || db::has_open_node_lifecycle_operation(node).await? {
        return Err(ApiError::conflict(
            "node.busy",
            format!("another Operation holds node {node}"),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeQuery {
    node: String,
}

// ---- tools ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    node: String,
    /// Also the packages that were only observed.
    #[serde(default)]
    observed: bool,
}

/// The node's Tools, for any caller that lists collections. What was observed of the node's packages needs the authority
/// that [`scan`] needs, whoever reads it: without that, the evidence is left out and `observed` is refused.
async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    if q.observed {
        crate::api::require_access(&state, &caller, &Scope::Hub).await?;
        require_node(&q.node).await?;
        let all = tdb::list_all(&q.node).await?;
        return Ok(data(all.iter().map(view).collect::<Vec<_>>()));
    }
    require_node(&q.node).await?;
    let mut tools: Vec<Value> = tdb::list(&q.node).await?.iter().map(view).collect();
    let inventory = access::admit(&state, &caller, &Scope::Hub).await?;
    if inventory.is_err() {
        for tool in &mut tools {
            if let Some(tool) = tool.as_object_mut() {
                tool.remove("observation");
            }
        }
    }
    Ok(data(tools))
}

async fn show(Path(raw): Path<String>) -> ApiResult {
    let tool = find_record(&raw).await?;
    let mut out = view(&tool);
    out["advisory_findings"] = advisory_findings(tool.id).await?;
    out["processes"] = json!(tdb::dependents(tool.id).await?);
    Ok(data(out))
}

/// What Tasks keeps of the advisories that name the package `tool`. Without Tasks nobody keeps any, which is no reason to refuse the
/// Tool itself.
async fn advisory_findings(tool: i64) -> ApiResult<Value> {
    let Ok(findings) = laravel::resolve::<dyn AdvisoryFindings>().await else {
        return Ok(Value::Null);
    };
    let host = laravel::resolve::<dyn Host>().await?;
    Ok(json!(findings.of_tool(&*host, tool).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinBody {
    pinned: bool,
}

async fn pin(state: Inject<AppState>, Path(raw): Path<String>, bytes: Bytes) -> ApiResult {
    let PinBody { pinned } = body(&bytes)?;
    let tool = find_tool(&raw).await?;
    let (tool, wake_platform) = {
        let _claim = hold(&state, &tool.node).await?;
        let mut tool = find_tool(&raw).await?;
        let was_pinned = tool.pinned;
        tdb::set_pinned(tool.id, pinned).await?;
        tool.pinned = pinned;
        let wake_platform = if was_pinned && !pinned && tool.is_orbit_app() {
            match db::get_node(&tool.node)
                .await?
                .as_ref()
                .map(|node| node.platform.as_str())
            {
                Some(platform) if is_ios_platform(platform) => Some(CommitPlatform::Ios),
                Some("macos") => Some(CommitPlatform::Macos),
                _ => None,
            }
        } else {
            None
        };
        (tool, wake_platform)
    };
    match wake_platform {
        Some(CommitPlatform::Ios) => state.wake_orbit_ios_delivery(None),
        Some(CommitPlatform::Macos) => state.wake_orbit_app_delivery(false),
        None => {}
    }
    Ok(data(view(&tool)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallBody {
    pinned: Option<bool>,
    node: String,
    manager: String,
    package: String,
    #[serde(default)]
    desired_version: Option<String>,
    #[serde(default)]
    version_constraint: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    release: Option<Release>,
    enabled: Option<bool>,
}

fn valid_package_for_manager(manager: &str, package: &str) -> bool {
    let lower_segment = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && s.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    };
    match manager {
        "mas" => {
            (1..=20).contains(&package.len())
                && package.bytes().all(|b| b.is_ascii_digit())
                && package.bytes().any(|b| b != b'0')
        }
        "brew" | "brew-cask" => {
            !package.is_empty()
                && package.len() <= 128
                && !package.starts_with('-')
                && !package.contains("..")
                && package.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'@' | b'.' | b'/')
                })
        }
        "composer" => {
            let Some((vendor, name)) = package.split_once('/') else {
                return false;
            };
            package.len() <= 128
                && !name.contains('/')
                && lower_segment(vendor)
                && lower_segment(name)
        }
        "bun" | "vp" | "pnpm" | "npm" => {
            if package.is_empty() || package.len() > 128 || package.contains("..") {
                return false;
            }
            if let Some(rest) = package.strip_prefix('@') {
                let Some((scope, name)) = rest.split_once('/') else {
                    return false;
                };
                !name.contains('/') && lower_segment(scope) && lower_segment(name)
            } else {
                !package.contains('/') && lower_segment(package)
            }
        }
        "uv" => {
            (1..=128).contains(&package.len())
                && !package.contains("..")
                && package.starts_with(|c: char| c.is_ascii_alphanumeric())
                && package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        }
        "cargo" => {
            (1..=64).contains(&package.len())
                && package.starts_with(|c: char| c.is_ascii_alphabetic())
                && package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }
        tdb::ORBIT_MANAGER => {
            valid_package(package) || orbit_proto::macos_signing::is_valid_target_id(package)
        }
        _ => valid_package(package),
    }
}

/// Checks the manager, node eligibility and package of a new Tool.
fn check_new(node: &db::Node, manager: &str, package: &str) -> ApiResult<()> {
    check_manager(node, manager)?;
    if !valid_package_for_manager(manager, package) {
        return Err(invalid("tool.package_invalid", "package"));
    }
    if manager == tdb::AGENT_MANAGER && package != tdb::AGENT_PACKAGE {
        return Err(invalid(
            "tool.package_invalid",
            "manager 'agent' is a deprecated alias for 'orbit' and only supports 'orbit-agent'",
        ));
    }
    if manager == tdb::ORBIT_MANAGER && package != tdb::AGENT_PACKAGE && node.platform != "macos" {
        return Err(invalid(
            "tool.package_invalid",
            "orbit manager supports non-core app packages on macOS, iOS, and iPadOS nodes only",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitPlatform {
    Macos,
    Ios,
}

impl CommitPlatform {
    const fn label(self) -> &'static str {
        match self {
            Self::Macos => "macOS",
            Self::Ios => "iOS/iPadOS",
        }
    }

    fn wake(self, state: &AppState, force_tool_id: Option<i64>) {
        match self {
            Self::Macos => state.wake_orbit_app_delivery(force_tool_id.is_some()),
            Self::Ios => state.wake_orbit_ios_delivery(force_tool_id),
        }
    }
}

struct ResolvedOrbitMacApp {
    package: String,
    display_name: Option<String>,
}

async fn resolve_orbit_macos_app(package: &str) -> ApiResult<ResolvedOrbitMacApp> {
    use orbit_hub_core::release_pipelines::{MacAppLookup, find_managed_mac_app};

    let pipelines: Vec<_> = orbit_hub_core::release_pipelines::list_enabled_release_pipelines()
        .await
        .map_err(|err| ApiError::from(laravel::Error::msg(err.to_string())))?
        .into_iter()
        .map(|record| record.pipeline)
        .collect();
    match find_managed_mac_app(&pipelines, package) {
        MacAppLookup::Managed(app) => Ok(ResolvedOrbitMacApp {
            display_name: app.display_name(),
            package: app.package,
        }),
        MacAppLookup::Disabled => Err(invalid(
            "tool.package_invalid",
            format!("macOS app delivery is disabled for Orbit package {package:?}"),
        )),
        MacAppLookup::Unknown => Err(invalid(
            "tool.package_invalid",
            format!(
                "unknown Orbit macOS app package {package:?}; expected a built-in app (conn, conn_server, orbit, remote-control) or an enabled macos_app release pipeline"
            ),
        )),
    }
}

async fn resolve_orbit_ios_app(package: &str) -> ApiResult<ResolvedOrbitMacApp> {
    let pipelines = orbit_hub_core::release_pipelines::list_enabled_release_pipelines()
        .await
        .map_err(|err| ApiError::from(laravel::Error::msg(err.to_string())))?;
    for record in pipelines {
        let pipeline = record.pipeline;
        if pipeline.kind != orbit_hub_core::release_pipelines::PipelineKind::IosDevice {
            continue;
        }
        let Some(ios_cfg) = pipeline.ios_delivery.as_ref() else {
            continue;
        };
        let matches = pipeline.effective_package() == package
            || pipeline.id.as_str() == package
            || ios_cfg.target_id.as_str() == package;
        if !matches {
            continue;
        }
        let canonical = pipeline.effective_package().to_owned();
        return Ok(ResolvedOrbitMacApp {
            package: canonical,
            display_name: pipeline.display_name,
        });
    }
    Err(invalid(
        "tool.package_invalid",
        format!(
            "unknown or disabled Orbit iOS/iPadOS app package {package:?}; expected an enabled ios_device release pipeline"
        ),
    ))
}

async fn install_orbit_app(
    state: &AppState,
    node: &db::Node,
    b: &InstallBody,
    platform: CommitPlatform,
) -> ApiResult<Response> {
    let label = platform.label();
    if b.desired_version.is_some() {
        return Err(invalid(
            "tool.package_invalid",
            format!(
                "Orbit {label} apps track the latest published release and do not accept desired_version"
            ),
        ));
    }
    if b.release.is_some() {
        return Err(invalid(
            "tool.package_invalid",
            format!("Orbit {label} apps do not accept a manual release pin"),
        ));
    }
    if b.version_constraint.is_some() {
        return Err(invalid(
            "tool.constraint_invalid",
            "only an apt Tool takes a version_constraint",
        ));
    }
    if b.repository.is_some() {
        return Err(invalid(
            "tool.repository_invalid",
            "only apt Tools come from an apt repository",
        ));
    }
    let resolved = match platform {
        CommitPlatform::Macos => resolve_orbit_macos_app(&b.package).await?,
        CommitPlatform::Ios => resolve_orbit_ios_app(&b.package).await?,
    };
    let now = Utc::now();
    let (status_code, tool, force_ios_retry) = super::transaction(async || {
        if let Some(existing) = tdb::find_orbit_app(&node.name, &resolved.package).await? {
            if let Some(pinned) = b.pinned
                && existing.pinned != pinned
            {
                tdb::set_pinned(existing.id, pinned).await?;
            }
            if existing.display_name.is_none()
                && let Some(name) = resolved.display_name.as_deref()
            {
                tdb::set_display_name(existing.id, Some(name)).await?;
            }
            let retrying_failed = existing.status == "failed";
            if retrying_failed {
                tdb::reset_orbit_app_for_force_update(existing.id, now).await?;
            }
            let fresh = tdb::get(existing.id)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("tool {} not found", existing.id)))?;
            return Ok((StatusCode::OK, fresh, retrying_failed));
        }
        let enrolled = tdb::ensure_orbit_app_enrolled(
            &node.name,
            &resolved.package,
            resolved.display_name.as_deref(),
            now,
        )
        .await?;
        if let Some(pinned) = b.pinned
            && pinned
        {
            tdb::set_pinned(enrolled.id, true).await?;
        }
        let fresh = tdb::get(enrolled.id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("tool {} not found", enrolled.id)))?;
        Ok((StatusCode::CREATED, fresh, false))
    })
    .await?;
    let force_tool_id = match platform {
        CommitPlatform::Macos => Some(tool.id),
        CommitPlatform::Ios => force_ios_retry.then_some(tool.id),
    };
    platform.wake(state, force_tool_id);
    Ok((status_code, data(view(&tool))).into_response())
}

async fn update_orbit_app(
    state: &AppState,
    raw: &str,
    tool: &Tool,
    b: &UpdateBody,
    platform: CommitPlatform,
) -> ApiResult<Response> {
    let label = platform.label();
    if b.desired_version.as_ref().is_some_and(Option::is_some) {
        return Err(invalid(
            "tool.package_invalid",
            format!(
                "Orbit {label} apps track the latest published release and do not accept desired_version"
            ),
        ));
    }
    if b.release.is_some() {
        return Err(invalid(
            "tool.package_invalid",
            format!("Orbit {label} apps do not accept a manual release pin"),
        ));
    }
    if b.repository.as_ref().is_some_and(Option::is_some) {
        return Err(invalid(
            "tool.repository_invalid",
            "only apt Tools come from an apt repository",
        ));
    }
    if matches!(tool.status.as_str(), "installing" | "updating" | "removing") {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot update in this state",
                tool.id, tool.status
            ),
        ));
    }
    let now = Utc::now();
    let updated = super::transaction(async || {
        let current = find_tool(raw).await?;
        if matches!(
            current.status.as_str(),
            "installing" | "updating" | "removing"
        ) {
            return Err(refuse(
                "tool.state_invalid",
                format!(
                    "tool {} is {} and cannot update in this state",
                    current.id, current.status
                ),
            ));
        }
        if let Some(pinned) = b.pinned
            && current.pinned != pinned
        {
            tdb::set_pinned(current.id, pinned).await?;
        }
        tdb::reset_orbit_app_for_force_update(current.id, now).await?;
        tdb::get(current.id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("tool {} not found", current.id)))
    })
    .await?;
    platform.wake(state, Some(updated.id));
    Ok(data(view(&updated)).into_response())
}

async fn remove_orbit_app(raw: &str, tool: &Tool) -> ApiResult<Response> {
    if matches!(tool.status.as_str(), "installing" | "updating" | "removing") {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot remove in this state",
                tool.id, tool.status
            ),
        ));
    }
    let id = tool.id;
    super::transaction(async || {
        let current = find_tool(raw).await?;
        if matches!(
            current.status.as_str(),
            "installing" | "updating" | "removing"
        ) {
            return Err(refuse(
                "tool.state_invalid",
                format!(
                    "tool {} is {} and cannot remove in this state",
                    current.id, current.status
                ),
            ));
        }
        let processes = tdb::dependents(current.id).await?;
        if !processes.is_empty() {
            return Err(refuse(
                "tool.in_use",
                format!("Processes {processes:?} run this Tool; remove them first"),
            ));
        }
        tdb::delete(current.id).await?;
        Ok(())
    })
    .await?;
    Ok(data(json!({"id": id, "deleted": true})).into_response())
}

fn check_enabled(manager: &str, package: &str, enabled: Option<bool>) -> ApiResult<()> {
    match (tdb::is_core_tool(manager, package), enabled) {
        (_, None) | (true, Some(true)) => Ok(()),
        (true, Some(false)) => Err(core_refusal()),
        (false, Some(_)) => Err(invalid(
            "validation.failed",
            "enabled is only defined for the agent",
        )),
    }
}

fn core_refusal() -> ApiError {
    refuse(
        "tool.core",
        "the agent Tool cannot be removed or turned off",
    )
}

async fn install(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: InstallBody = body(&bytes)?;
    let node = require_node(&b.node).await?;
    let manager = normalize_manager(&b.manager, &b.package);
    if manager == tdb::ORBIT_MANAGER
        && b.package != tdb::AGENT_PACKAGE
        && is_ios_platform(&node.platform)
    {
        if !valid_package_for_manager(&manager, &b.package) {
            return Err(invalid("tool.package_invalid", "package"));
        }
        check_enabled(&manager, &b.package, b.enabled)?;
        return install_orbit_app(&state, &node, &b, CommitPlatform::Ios).await;
    }
    check_new(&node, &manager, &b.package)?;
    check_enabled(&manager, &b.package, b.enabled)?;
    if manager == tdb::ORBIT_MANAGER && b.package != tdb::AGENT_PACKAGE && node.platform == "macos"
    {
        return install_orbit_app(&state, &node, &b, CommitPlatform::Macos).await;
    }
    check_pin(
        &manager,
        &b.package,
        b.desired_version.as_deref(),
        b.release.as_ref(),
    )?;
    check_agent_pin(
        &state,
        &node,
        &manager,
        &b.package,
        b.desired_version.as_deref(),
        b.release.as_ref(),
    )
    .await?;
    check_reserved(&state, &b.node, &manager, &b.package)?;
    ensure_tool_node_available(&state, &b.node).await?;
    let existing = tdb::find(&b.node, &manager, &b.package).await?;
    if let Some(t) = &existing {
        check_retryable(t, "install")?;
    }
    let constraint = kept_constraint(existing.as_ref(), b.version_constraint.as_deref())?;
    check_constraint(&manager, constraint, b.desired_version.as_deref())?;
    let repository = match &b.repository {
        Some(name) => Some(usable_repository(&b.node, &manager, name).await?),
        None => None,
    };
    let previous = existing.as_ref().and_then(Tool::rollback_intent);
    let now = Utc::now();
    let repo_id = repository.as_ref().map(|r| r.id);
    let (op, tool, deferred_existing) = super::transaction(async || {
        ensure_tool_node_available(&state, &b.node).await?;
        let existing = tdb::find(&b.node, &manager, &b.package).await?;
        if let Some(t) = &existing {
            check_retryable(t, "install")?;
            if db::has_open_tool_operation(t.id).await? {
                return Err(refuse(
                    "node.busy",
                    format!("another Operation holds tool {}", t.id),
                ));
            }
        }
        match &existing {
            Some(t) => {
                let input = json!({"tool_id": t.id, "manager": manager, "package": b.package,
                    "desired_version": b.desired_version, "version_constraint": constraint, "repository": b.repository,
                    "previous": previous});
                let op = operations::record(&b.node, jobs::INSTALL, input).await?;
                if op.status == db::Status::Running {
                    let status = if t.status == "installed" {
                        "updating"
                    } else {
                        "installing"
                    };
                    tdb::set_intent(
                        t.id,
                        b.desired_version.as_deref(),
                        repo_id,
                        b.release.as_ref(),
                        status,
                        now,
                    )
                    .await?;
                    tdb::set_constraint(t.id, constraint).await?;
                    tdb::set_for_devices(t.id, false).await?;
                    if let Some(pinned) = b.pinned {
                        tdb::set_pinned(t.id, pinned).await?;
                    }
                    Ok((op, t.id, false))
                } else {
                    Ok((op, t.id, true))
                }
            }
            None => {
                let id = tdb::insert(
                    &NewTool {
                        node: &b.node,
                        manager: &manager,
                        package: &b.package,
                        desired_version: b.desired_version.as_deref(),
                        version_constraint: constraint,
                        apt_repository_id: repo_id,
                        release: b.release.as_ref(),
                        status: "installing",
                        installed_version: None,
                        owned: tdb::is_core_tool(&manager, &b.package),
                    },
                    now,
                )
                .await?
                .id;
                if let Some(pinned) = b.pinned {
                    tdb::set_pinned(id, pinned).await?;
                }
                let input = json!({"tool_id": id, "manager": manager, "package": b.package,
                    "desired_version": b.desired_version, "version_constraint": constraint, "repository": b.repository,
                    "previous": previous});
                Ok((
                    operations::record(&b.node, jobs::INSTALL, input).await?,
                    id,
                    false,
                ))
            }
        }
    })
    .await?;
    let held = vec![crate::locks::Key::node(
        db::node_ids::require(&b.node).await?,
    )];
    if deferred_existing {
        let desired_version = b.desired_version;
        let constraint = constraint.map(str::to_owned);
        let release = b.release;
        let pinned = b.pinned;
        operations::run(&state, op.clone(), move |s| async move {
            let apply = db::transaction(async |_| {
                let Some(t) = tdb::get(tool).await? else {
                    return Ok(Err(operations::JobError::from(format!(
                        "tool {tool} was removed"
                    ))));
                };
                if !retryable(&t, "install") {
                    return Ok(Err(operations::JobError::coded(
                        "tool.state_invalid",
                        format!(
                            "tool {} is {} and cannot install in this state",
                            t.id, t.status
                        ),
                    )));
                }
                let status = if t.status == "installed" {
                    "updating"
                } else {
                    "installing"
                };
                tdb::set_intent(
                    t.id,
                    desired_version.as_deref(),
                    repo_id,
                    release.as_ref(),
                    status,
                    Utc::now(),
                )
                .await?;
                tdb::set_constraint(t.id, constraint.as_deref()).await?;
                tdb::set_for_devices(t.id, false).await?;
                if let Some(pinned) = pinned {
                    tdb::set_pinned(t.id, pinned).await?;
                }
                Ok(Ok(()))
            })
            .await
            .map_err(|err| operations::JobError::from(err.to_string()))?;
            apply?;
            jobs::write(s, tool, "install", held).await
        });
    } else {
        operations::run(&state, op.clone(), move |s| {
            jobs::write(s, tool, "install", held)
        });
    }
    Ok(accepted(op))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    pinned: Option<bool>,
    #[serde(default, deserialize_with = "double")]
    desired_version: Option<Option<String>>,
    #[serde(default, deserialize_with = "double")]
    repository: Option<Option<String>>,
    #[serde(default)]
    release: Option<Release>,
    enabled: Option<bool>,
}

async fn update(
    state: Inject<AppState>,
    Path(raw): Path<String>,
    bytes: Bytes,
) -> ApiResult<Response> {
    let b: UpdateBody = if bytes.iter().all(u8::is_ascii_whitespace) {
        UpdateBody::default()
    } else {
        body(&bytes)?
    };
    let tool = find_tool(&raw).await?;
    check_enabled(&tool.manager, &tool.package, b.enabled)?;
    let node = require_node(&tool.node).await?;
    if tool.is_orbit_app() && is_ios_platform(&node.platform) {
        return update_orbit_app(&state, &raw, &tool, &b, CommitPlatform::Ios).await;
    }
    check_manager(&node, &tool.manager)?;
    if tool.is_orbit_app() && node.platform == "macos" {
        return update_orbit_app(&state, &raw, &tool, &b, CommitPlatform::Macos).await;
    }
    Ok(accepted(start_update(&state, &node, &raw, b).await?))
}

/// Starts the `tool.update` of the release Tool `id` to `version` as `release` pins it, as `tool:update` does.
///
/// # Errors
/// Every refusal of `tool:update`.
pub async fn update_release(
    state: &AppState,
    id: i64,
    version: Option<String>,
    release: Release,
) -> ApiResult<db::Operation> {
    let raw = id.to_string();
    let node = require_node(&find_tool(&raw).await?.node).await?;
    let change = UpdateBody {
        desired_version: Some(version),
        release: Some(release),
        ..UpdateBody::default()
    };
    start_update(state, &node, &raw, change).await
}

async fn start_update(
    state: &AppState,
    node: &db::Node,
    raw: &str,
    b: UpdateBody,
) -> ApiResult<db::Operation> {
    ensure_tool_node_available(state, &node.name).await?;
    let tool = find_tool(raw).await?;
    check_retryable(&tool, "update")?;
    let desired = b.desired_version.unwrap_or(tool.desired_version.clone());
    let release = b.release.or(tool.release.clone());
    check_pin(
        &tool.manager,
        &tool.package,
        desired.as_deref(),
        release.as_ref(),
    )?;
    check_agent_pin(
        state,
        node,
        &tool.manager,
        &tool.package,
        desired.as_deref(),
        release.as_ref(),
    )
    .await?;
    check_reserved(state, &tool.node, &tool.manager, &tool.package)?;
    check_constraint(
        &tool.manager,
        tool.version_constraint.as_deref(),
        desired.as_deref(),
    )?;
    let repository_name = b.repository.unwrap_or(tool.repository.clone());
    let repository = match &repository_name {
        Some(name) => Some(usable_repository(&tool.node, &tool.manager, name).await?),
        None => None,
    };
    let id = tool.id;
    let node_name = tool.node.clone();
    let repo_id = repository.as_ref().map(|r| r.id);
    let op = super::transaction(async || {
        ensure_tool_node_available(state, &node_name).await?;
        let current = find_tool(raw).await?;
        check_retryable(&current, "update")?;
        if db::has_open_tool_operation(current.id).await? {
            return Err(refuse(
                "node.busy",
                format!("another Operation holds tool {}", current.id),
            ));
        }
        let repository = repository
            .as_ref()
            .zip(repository_name.as_deref())
            .map(|(r, name)| (r.id, name));
        Ok(jobs::record_update(
            &current,
            desired.as_deref(),
            repository,
            release.as_ref(),
            b.pinned,
            current.is_core(),
        )
        .await?)
    })
    .await?;
    let held = vec![crate::locks::Key::node(
        db::node_ids::require(&node_name).await?,
    )];
    if op.status == db::Status::Queued {
        let deferred = jobs::DeferredUpdate {
            tool_id: id,
            desired,
            repository_id: repo_id,
            release,
            pinned: b.pinned,
        };
        operations::run(state, op.clone(), move |s| {
            jobs::write_deferred_update(s, deferred, held)
        });
    } else {
        operations::run(state, op.clone(), move |s| {
            jobs::write(s, id, "update", held)
        });
    }
    Ok(op)
}

async fn remove(state: Inject<AppState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let tool = find_tool(&raw).await?;
    if tool.is_core() {
        return Err(core_refusal());
    }
    let node = require_node(&tool.node).await?;
    if tool.is_orbit_app() && is_ios_platform(&node.platform) {
        return remove_orbit_app(&raw, &tool).await;
    }
    check_manager(&node, &tool.manager)?;
    if tool.is_orbit_app() && node.platform == "macos" {
        return remove_orbit_app(&raw, &tool).await;
    }
    check_removal_settled(&state, &tool).await?;
    ensure_tool_node_available(&state, &tool.node).await?;
    let tool = find_tool(&raw).await?;
    let confirmed_gone = check_removal_settled(&state, &tool).await?;
    check_retryable(&tool, "remove")?;
    // A reserved package — or a timed-out removal whose package the node now confirms absent — is
    // only given up: the agent forgets the record and never removes the package (Orbit's relinquish).
    let id = tool.id;
    let op = super::transaction(async || {
        ensure_tool_node_available(&state, &tool.node).await?;
        if db::has_open_tool_operation(id).await? {
            return Err(refuse(
                "node.busy",
                format!("another Operation holds tool {id}"),
            ));
        }
        let processes = tdb::dependents(tool.id).await?;
        if !processes.is_empty() {
            return Err(refuse(
                "tool.in_use",
                format!("Processes {processes:?} run this Tool; remove them first"),
            ));
        }
        let input = json!({"tool_id": id, "manager": tool.manager, "package": tool.package});
        let op = operations::record(&tool.node, jobs::REMOVE, input).await?;
        if op.status == db::Status::Running {
            if tool.owned
                && (confirmed_gone
                    || reserved_code(&state, &tool.node, &tool.manager, &tool.package).is_some())
            {
                tdb::relinquish(id).await?;
            }
            tdb::set_status(id, "removing", Utc::now()).await?;
        }
        Ok(op)
    })
    .await?;
    let deferred = op.status == db::Status::Queued;
    operations::run(&state, op.clone(), move |s| async move {
        if deferred {
            super::transaction(async || {
                let current = tdb::get(id)
                    .await?
                    .ok_or_else(|| ApiError::not_found(format!("tool {id} not found")))?;
                let confirmed_gone = check_removal_settled(&s, &current).await?;
                check_retryable(&current, "remove")?;
                let processes = tdb::dependents(id).await?;
                if !processes.is_empty() {
                    return Err(refuse(
                        "tool.in_use",
                        format!("Processes {processes:?} run this Tool; remove them first"),
                    ));
                }
                if current.owned
                    && (confirmed_gone
                        || reserved_code(&s, &current.node, &current.manager, &current.package)
                            .is_some())
                {
                    tdb::relinquish(id).await?;
                }
                tdb::set_status(id, "removing", Utc::now()).await?;
                Ok(())
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?;
        }
        jobs::remove(s, id).await
    });
    Ok(accepted(op))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ConvergeBody {
    #[serde(default)]
    tool_ids: Option<Vec<i64>>,
}

/// tool:converge: sends every chosen Tool (all of the node's by default) to the agent, whatever the
/// node reports. `node:converge` sends only the Tools that differ.
async fn converge(
    state: Inject<AppState>,
    Path(node): Path<String>,
    bytes: Bytes,
) -> ApiResult<Response> {
    let b: ConvergeBody = if bytes.iter().all(u8::is_ascii_whitespace) {
        ConvergeBody::default()
    } else {
        body(&bytes)?
    };
    let record = require_node(&node).await?;
    check_node_eligible(&record)?;
    ensure_tool_node_available(&state, &node).await?;
    let tools = tdb::list(&node).await?;
    let chosen: Vec<&Tool> = match &b.tool_ids {
        Some(ids) if ids.is_empty() => {
            return Err(ApiError::validation(
                "tool_ids",
                "must name at least one Tool",
            ));
        }
        Some(ids) => {
            let mut chosen = Vec::new();
            for id in ids {
                let t = tools.iter().find(|t| t.id == *id).ok_or_else(|| {
                    ApiError::validation("tool_ids", format!("tool {id} is not on node {node}"))
                })?;
                if t.is_core() && t.release.is_none() {
                    return Err(invalid(
                        "tool.release_invalid",
                        "the agent Tool has no pinned version; set one with tool:update",
                    ));
                }
                if tdb::is_orbit_or_agent_manager(&t.manager) && !t.is_core() {
                    return Err(invalid(
                        "tool.scope_invalid",
                        format!(
                            "tool {id} is an Orbit-delivered app and is not converged via tool:converge"
                        ),
                    ));
                }
                if t.is_removing() {
                    return Err(invalid(
                        "tool.scope_invalid",
                        format!(
                            "tool {id} is being removed or its removal failed; finish with tool:remove"
                        ),
                    ));
                }
                if t.resting {
                    return Err(invalid(
                        "tool.scope_invalid",
                        format!(
                            "tool {id} is there only for Simulators, which are off; install it with tool:install to keep it"
                        ),
                    ));
                }
                if !chosen.iter().any(|c: &&Tool| c.id == t.id) {
                    chosen.push(t);
                }
            }
            chosen
        }
        None => tools
            .iter()
            .filter(|t| crate::converge::desired_tool(t).is_some())
            .collect(),
    };
    for tool in &chosen {
        check_manager(&record, &tool.manager)?;
        check_agent_pin(
            &state,
            &record,
            &tool.manager,
            &tool.package,
            tool.desired_version.as_deref(),
            tool.release.as_ref(),
        )
        .await?;
    }
    let ids: Vec<i64> = chosen.iter().map(|t| t.id).collect();
    let input = json!({"tool_ids": ids});
    let n = node.clone();
    let op = super::transaction(async || {
        ensure_tool_node_available(&state, &node).await?;
        for id in &ids {
            if db::has_open_tool_operation(*id).await? {
                return Err(refuse(
                    "node.busy",
                    format!("another Operation holds tool {id}"),
                ));
            }
        }
        Ok(operations::record(&node, jobs::CONVERGE, input).await?)
    })
    .await?;
    operations::run(&state, op.clone(), move |s| jobs::converge(s, n, ids));
    Ok(accepted(op))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptBody {
    pinned: Option<bool>,
    node: String,
    manager: String,
    package: String,
    #[serde(default)]
    desired_version: Option<String>,
    #[serde(default)]
    version_constraint: Option<String>,
    #[serde(default)]
    repository: Option<String>,
}

/// tool:adopt: records ownership of a package the node's newest report shows installed. Nothing
/// runs on the node.
async fn adopt(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: AdoptBody = body(&bytes)?;
    let node = require_node(&b.node).await?;
    if tdb::is_core_tool(&b.manager, &b.package) {
        return Err(refuse("tool.core", "Orbit already owns the agent Tool"));
    }
    if tdb::is_orbit_or_agent_manager(&b.manager) {
        return Err(refuse(
            "tool.adoption_unsupported",
            "Orbit-managed packages cannot be adopted",
        ));
    }
    check_new(&node, &b.manager, &b.package)?;
    if !matches!(
        b.manager.as_str(),
        "apt"
            | "brew"
            | "brew-cask"
            | "mas"
            | "composer"
            | "bun"
            | "vp"
            | "uv"
            | "cargo"
            | "pnpm"
            | "npm"
    ) {
        return Err(refuse(
            "tool.adoption_unsupported",
            "only apt, brew, brew-cask, mas, composer, bun, vp, uv, cargo, pnpm and npm packages can be adopted; install a release Tool",
        ));
    }
    check_pin(&b.manager, &b.package, b.desired_version.as_deref(), None)?;
    // Orbit: a role's package is the role's; a host package is not adoptable.
    match reserved_code(&state, &b.node, &b.manager, &b.package) {
        Some(code) if code == PROTECTED => {
            return Err(refuse(
                "tool.adoption_unsupported",
                format!(
                    "{} is protected on Orbit hosts; it cannot be adopted",
                    b.package
                ),
            ));
        }
        Some(_) => check_reserved(&state, &b.node, &b.manager, &b.package)?,
        None => {}
    }
    let _claim = hold(&state, &b.node).await?;
    let existing = tdb::find(&b.node, &b.manager, &b.package).await?;
    if let Some(t) = &existing {
        check_retryable(t, "adopt")?;
    }
    let constraint = kept_constraint(existing.as_ref(), b.version_constraint.as_deref())?;
    let checked = check_constraint(&b.manager, constraint, b.desired_version.as_deref())?;
    let repository = match &b.repository {
        Some(name) => Some(usable_repository(&b.node, &b.manager, name).await?),
        None => None,
    };
    let node_state = state
        .presence
        .is_online(&b.node)
        .then(|| state.node_states.latest(&b.node))
        .flatten()
        .ok_or_else(|| {
            refuse(
                "tool.not_observed",
                format!(
                    "the agent has not reported the {} packages on node {} yet",
                    b.manager, b.node
                ),
            )
        })?;
    let observed = node_state.tools.get(&b.manager).ok_or_else(|| {
        refuse(
            "tool.not_observed",
            format!(
                "the agent has not reported the {} packages on node {} yet",
                b.manager, b.node
            ),
        )
    })?;
    let version = observed.get(&b.package).cloned().ok_or_else(|| {
        refuse(
            "tool.package_absent",
            format!("{} is not installed", b.package),
        )
    })?;
    if b.desired_version.as_deref().is_some_and(|v| v != version) {
        return Err(refuse(
            "tool.installed_version_mismatch",
            format!("{} is installed at {version}", b.package),
        ));
    }
    if let Some(c) = &checked {
        let normalized = normalize_debian(&version).ok_or_else(|| {
            refuse(
                "tool.installed_version_unparseable",
                format!(
                    "{} {version} cannot be compared with the constraint",
                    b.package
                ),
            )
        })?;
        if !c.allows(&normalized) {
            return Err(refuse(
                "tool.installed_version_constraint_violated",
                format!("{} {version} is outside the constraint", b.package),
            ));
        }
    }
    if let Some(repo) = &repository
        && !repository_matches(&node_state, &state.name_prefix, repo)
    {
        return Err(refuse(
            "tool.repository_adoption_mismatch",
            format!(
                "the apt source or signing key on node {} does not match repository {}",
                b.node, repo.name
            ),
        ));
    }
    let now = Utc::now();
    let (tool, outcome) = super::transaction(async || {
        let repo = repository.as_ref().map(|r| r.id);
        let (id, outcome) = match existing.as_ref() {
            Some(t) => {
                let outcome = if t.status == "installed" && t.owned {
                    "unchanged"
                } else {
                    "applied"
                };
                tdb::adopt(t.id, b.desired_version.as_deref(), repo, &version, now).await?;
                tdb::set_constraint(t.id, constraint).await?;
                tdb::set_for_devices(t.id, false).await?;
                (t.id, outcome)
            }
            None => {
                let t = tdb::insert(
                    &NewTool {
                        node: &b.node,
                        manager: &b.manager,
                        package: &b.package,
                        desired_version: b.desired_version.as_deref(),
                        version_constraint: constraint,
                        apt_repository_id: repo,
                        release: None,
                        status: "installed",
                        installed_version: Some(&version),
                        owned: true,
                    },
                    now,
                )
                .await?;
                (t.id, "applied")
            }
        };
        if let Some(pinned) = b.pinned {
            tdb::set_pinned(id, pinned).await?;
        }
        if let Some(display_name) = node_state
            .tool_names
            .get(&b.manager)
            .and_then(|m| m.get(&b.package))
        {
            tdb::set_display_name(id, Some(display_name)).await?;
        }
        if let Some(mgr_updates) = node_state
            .tool_updates
            .get(&b.manager)
            .filter(|updates| covers(updates, &b.package, &version))
        {
            let update = mgr_updates.get(&b.package);
            tdb::set_update_availability(
                id,
                update.and_then(|u| u.available_version.as_deref()),
                update.is_some_and(|u| u.needs_quit),
                node_state.tool_updates_checked_at,
            )
            .await?;
        }
        Ok((id, outcome))
    })
    .await?;
    let tool = tdb::get(tool).await?.expect("adopted tool");
    let mut out = view(&tool);
    out["outcome"] = json!(outcome);
    let liveness = state.presence.of(&node);
    Ok((
        StatusCode::CREATED,
        data(json!({
            "tool": out,
            "agent": {
                "online": liveness.is_online(),
                "state": liveness.state(),
                "since": liveness.since(),
                "last_seen": state.presence.last_seen(&node.name),
            },
        })),
    )
        .into_response())
}

/// Asks the node's agent `kind` and answers what it reports.
async fn ask(state: &AppState, node: &str, kind: &str, failed: &'static str) -> ApiResult {
    check_node_eligible(&require_node(node).await?)?;
    super::require_named_node_online(state, node, "node.unavailable").await?;
    let out = operations::send_action(state, node, kind, json!({}))
        .await
        .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, failed, m.to_string()))?;
    let mut out = out;
    out["node"] = json!(node);
    Ok(data(out))
}

/// tool:scan: each Tool Manager's installed packages on the node. The Hub keeps the evidence; it makes nothing a Tool.
async fn scan(
    state: Inject<AppState>,
    query: Result<Query<NodeQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    check_node_eligible(&require_node(&q.node).await?)?;
    super::require_named_node_online(&state, &q.node, "node.unavailable").await?;
    // Before the node is asked, so a read that overlaps a later one never replaces it.
    let observed_at = Utc::now();
    let mut scan = operations::call(&state, &q.node, &orbit_proto::rpc::ToolScan {})
        .await
        .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, "tool.scan_failed", m))?;
    tdb::record_scan(&q.node, &mut scan.managers, observed_at).await?;
    let mut out = json!(scan);
    out["node"] = json!(q.node);
    out["observed_at"] = json!(observed_at);
    Ok(data(out))
}

/// tool:manager:list: each Tool Manager's state on the node and whether Orbit writes its packages.
async fn manager_list(
    state: Inject<AppState>,
    query: Result<Query<NodeQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    ask(
        &state,
        &q.node,
        action::TOOL_MANAGER_LIST,
        "tool.manager_list_failed",
    )
    .await
}

// ---- the Tool a Process runs ----

// ---- apt repositories ----

async fn find_repository(raw: &str) -> ApiResult<AptRepository> {
    let id = id(raw, "repository")?;
    tdb::get_repository(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("apt repository {id} not found")))
}

async fn repository_list(query: Result<Query<NodeQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    require_node(&q.node).await?;
    let repos: Vec<Value> = tdb::list_repositories(&q.node)
        .await?
        .iter()
        .map(repository_view)
        .collect();
    Ok(data(repos))
}

async fn repository_show(Path(raw): Path<String>) -> ApiResult {
    Ok(data(repository_view(&find_repository(&raw).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SigningKey {
    url: String,
    fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Auth {
    login: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    uris: Vec<String>,
    suites: Vec<String>,
    components: Vec<String>,
    #[serde(default)]
    architectures: Option<Vec<String>>,
    signing_key: SigningKey,
    #[serde(default)]
    auth: Option<Auth>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryBody {
    node: String,
    name: String,
    definition: Definition,
}

fn list_of(field: &str, items: &[String], ok: impl Fn(&str) -> bool) -> ApiResult<()> {
    let bad = || invalid("tool.repository_invalid", format!("definition.{field}"));
    if items.is_empty() || items.len() > 16 || !items.iter().all(|i| ok(i)) {
        return Err(bad());
    }
    let mut seen = items.to_vec();
    seen.sort();
    seen.dedup();
    if seen.len() != items.len() {
        return Err(bad());
    }
    Ok(())
}

/// The definition as stored and shown, without its login. Checks Orbit's `AptRepositoryRules`.
fn check_definition(d: &Definition) -> ApiResult<Value> {
    let word = |s: &str| {
        (1..=128).contains(&s.len())
            && s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    list_of("uris", &d.uris, valid_https)?;
    list_of("suites", &d.suites, word)?;
    list_of("components", &d.components, word)?;
    if let Some(arch) = &d.architectures {
        list_of("architectures", arch, |a| {
            (1..=32).contains(&a.len())
                && a.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && a.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })?;
    }
    if !valid_https(&d.signing_key.url) {
        return Err(invalid(
            "tool.repository_invalid",
            "definition.signing_key.url",
        ));
    }
    let fp = &d.signing_key.fingerprint;
    if !matches!(fp.len(), 40 | 64)
        || !fp
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
    {
        return Err(invalid(
            "tool.repository_invalid",
            "definition.signing_key.fingerprint must be 40 or 64 uppercase hex characters",
        ));
    }
    if let Some(a) = &d.auth
        && (!orbit_proto::apt_repository::auth_token(&a.login)
            || !orbit_proto::apt_repository::auth_token(&a.password))
    {
        return Err(invalid("tool.repository_invalid", "definition.auth"));
    }
    let mut out = json!({
        "uris": d.uris,
        "suites": d.suites,
        "components": d.components,
        "signing_key": {"url": d.signing_key.url, "fingerprint": fp},
    });
    if let Some(arch) = &d.architectures {
        out["architectures"] = json!(arch);
    }
    Ok(out)
}

/// The `(uri, suite)` pairs a definition serves.
fn entries(definition: &Value) -> Vec<(String, String)> {
    let strings = |key: &str| -> Vec<String> {
        definition[key]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let suites = strings("suites");
    strings("uris")
        .into_iter()
        .flat_map(|u| {
            suites
                .iter()
                .map(move |s| (u.trim_end_matches('/').to_owned(), s.clone()))
        })
        .collect()
}

async fn repository_add(
    state: Inject<AppState>,
    crate::api::SecretJson(b): crate::api::SecretJson<RepositoryBody>,
) -> ApiResult<Response> {
    let node = require_node(&b.node).await?;
    check_manager(&node, "apt")?;
    if !valid_repository_name(&b.name) {
        return Err(invalid(
            "tool.repository_invalid",
            "name must be lowercase words joined by -, at most 63 characters, not caddy or php",
        ));
    }
    let definition = check_definition(&b.definition)?;
    let auth = b
        .definition
        .auth
        .as_ref()
        .map(|a| json!({"login": a.login, "password": a.password}));
    ensure_tool_node_available(&state, &b.node).await?;
    let (op, id) = super::transaction(async || {
        ensure_tool_node_available(&state, &b.node).await?;
        let existing = tdb::list_repositories(&b.node).await?;
        for other in existing.iter().filter(|r| r.name != b.name) {
            let theirs = entries(&other.definition);
            if entries(&definition).iter().any(|e| theirs.contains(e)) {
                return Err(refuse(
                    "tool.repository_conflict",
                    format!("apt repository {} already uses the same URI and suite", other.name),
                ));
            }
        }
        if let Some(same) = existing.iter().find(|r| r.name == b.name) {
            if same.definition != definition {
                return Err(refuse(
                    "tool.repository_conflict",
                    "the node has this repository with another definition: remove it, then add it again",
                ));
            }
            if db::has_open_apt_repository_operation(same.id).await? {
                return Err(refuse(
                    "node.busy",
                    format!("another Operation holds apt repository {}", same.name),
                ));
            }
        }
        let repo = tdb::upsert_repository(&b.node, &b.name, &definition, auth, Utc::now()).await?;
        let input = json!({"repository_id": repo.id, "name": repo.name});
        Ok((
            operations::record(&b.node, jobs::APT_REPOSITORY_ADD, input).await?,
            repo.id,
        ))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| jobs::apt_repository_add(s, id));
    Ok(accepted(op))
}

async fn repository_remove(
    state: Inject<AppState>,
    Path(raw): Path<String>,
) -> ApiResult<Response> {
    let repo = find_repository(&raw).await?;
    let node = require_node(&repo.node).await?;
    check_manager(&node, "apt")?;
    ensure_tool_node_available(&state, &repo.node).await?;
    let repo = find_repository(&raw).await?;
    if repo.tool_count > 0 {
        return Err(refuse(
            "tool.repository_in_use",
            "Tools reference this apt repository: remove them first",
        ));
    }
    let id = repo.id;
    let op = super::transaction(async || {
        ensure_tool_node_available(&state, &repo.node).await?;
        if db::has_open_apt_repository_operation(id).await? {
            return Err(refuse(
                "node.busy",
                format!("another Operation holds apt repository {}", repo.name),
            ));
        }
        let input = json!({"repository_id": id, "name": repo.name});
        let op = operations::record(&repo.node, jobs::APT_REPOSITORY_REMOVE, input).await?;
        if op.status == db::Status::Running {
            tdb::set_repository_status(id, "removing", None, Utc::now()).await?;
        }
        Ok(op)
    })
    .await?;
    let deferred = op.status == db::Status::Queued;
    operations::run(&state, op.clone(), move |s| async move {
        if deferred {
            super::transaction(async || {
                let current = tdb::get_repository(id)
                    .await?
                    .ok_or_else(|| ApiError::not_found(format!("repository {id} not found")))?;
                if current.tool_count > 0 {
                    return Err(refuse(
                        "tool.repository_in_use",
                        "Tools reference this apt repository: remove them first",
                    ));
                }
                tdb::set_repository_status(id, "removing", None, Utc::now()).await?;
                Ok(())
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?;
        }
        jobs::apt_repository_remove(s, id).await
    });
    Ok(accepted(op))
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
