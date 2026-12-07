//! The Tool family: optional packages the Gateway manages per node, the signed apt repositories
//! they come from, and the agent Tool every node has.
//!
//! Ported from Orbit PHP (`hardimpactdev/orbit` `main`):
//! - `routes/api/tool.php` and `Http/Requests/Tools/{Store,Update,Adopt}ToolRequest`,
//!   `ConvergeToolsRequest`, `AptRepositoryRules`: endpoints, package/version/repository validation
//!   (Tool versions live only in SQLite, so Orbit's `tool:mode` and `tool:mode:set` are gone).
//! - `Actions/Tools/StartToolOperationAction.php` and `Domain/Tools/ToolNodeEligibility.php`:
//!   node and manager eligibility (`tool.node_unmanaged`, `tool.manager_unsupported`; Omega nodes
//!   have no separate inactive status row so `tool.node_inactive` does not apply), the `$retryable`
//!   failed-state retry matrix (`tool.state_invalid`), unsettled removal refusal
//!   (`tool.removal_unsettled`), reserved-package guards and relinquish-on-remove.
//! - `Domain/Tools/ToolConvergeIntent.php`: converge selection scope (`tool.scope_invalid` for
//!   withdrawn or removing Tools).
//! - `Domain/Tools/{ToolAdoption,OpenPgpPrimaryKeys}.php`: `tool:adopt` observation, constraint
//!   and deb822 source + OpenPGP keyring verification (`tool.repository_adoption_mismatch`); Omega
//!   omits Orbit's `ToolManagerRecord` setup table because `apt` and `release` need no separate
//!   manager provisioning.
//!
//! Writes answer 202 with an Operation and hold the node, as a converge does, so one change runs
//! on a node at a time. `tool:scan` and `tool:manager:list` ask the agent directly. A repository
//! login is a secret: it is stored encrypted, sent only to the agent, and never shown or put in an
//! Operation.

use axum::{
    body::Bytes,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use laravel::{container::Inject, routing::Router};
use orbit_proto::{
    action,
    state::{NodeState, PROTECTED, ROLE_OWNED},
    version::{Constraint, normalize_debian},
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState,
    converge::Claim,
    db::{
        self,
        tools::{self as tdb, AptRepository, NewTool, Release, Tool},
    },
    operations::{self, tools as jobs},
};

pub fn routes(route: &mut Router) {
    route.get("/tools", list);
    route.post("/tools", install);
    route.post("/tools/adopt", adopt);
    route.get("/tools/{tool}", show);
    route.post("/tools/{tool}/update", update);
    route.delete("/tools/{tool}", remove);
    route.post("/nodes/{node}/tools/converge", converge);
    route.get("/tool-inventory", scan);
    route.get("/tool-managers", manager_list);
    route.get("/apt-repositories", repository_list);
    route.post("/apt-repositories", repository_add);
    route.get("/apt-repositories/{repository}", repository_show);
    route.delete("/apt-repositories/{repository}", repository_remove);
}

// ---- views ----

fn view(t: &Tool) -> Value {
    json!({
        "id": t.id,
        "node": t.node,
        "manager": t.manager,
        "package": t.package,
        "status": t.status,
        "installed_version": t.installed_version,
        "failed_operation": t.failed_operation,
        "error_code": t.error_code,
        "repository": t.repository,
        "desired_version": t.desired_version,
        "version_constraint": t.version_constraint,
        "release": t.release,
        "owned": t.owned,
        "core": t.is_core(),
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

/// Ported from Orbit's `ToolNodeEligibility::allows()`: Linux and macOS nodes with a managed host
/// address may carry Tools; operator devices such as iPadOS are refused (`tool.node_unmanaged`).
fn check_node_eligible(node: &db::Node) -> ApiResult<()> {
    if !matches!(node.platform.as_str(), "linux" | "macos") || node.host.trim().is_empty() {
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

/// Ported from Orbit's `StartToolOperationAction::manager()`: checks node eligibility
/// (`tool.node_unmanaged`) and whether `manager` supports `node`'s platform
/// (`tool.manager_unsupported`). `composer`, `vp` and `brew` are read-only via `tool:scan`.
fn check_manager(node: &db::Node, manager: &str) -> ApiResult<()> {
    check_node_eligible(node)?;
    let supported = match manager {
        "apt" | "release" | tdb::AGENT_MANAGER => node.platform == "linux",
        _ => false,
    };
    if !supported {
        return Err(invalid(
            "tool.manager_unsupported",
            format!(
                "Orbit writes no {manager} packages on node {} ({}); apt and release run on Linux",
                node.name, node.platform
            ),
        ));
    }
    Ok(())
}

/// Ported from Orbit's `StartToolOperationAction::$retryable`: which Tool states may be retried by
/// which verb (`install`, `update`, `remove`, `adopt`). Any other combination refuses with
/// `tool.state_invalid`.
fn retryable(tool: &Tool, verb: &str) -> bool {
    let allowed = match tool.status.as_str() {
        "installed" => true,
        "installing" => verb != "update",
        "failed" if tool.withdrawn() => verb == "remove",
        "failed" => {
            verb == "adopt" || verb == "remove" || tool.failed_operation.as_deref() == Some(verb)
        }
        _ => false,
    };
    allowed && (verb != "update" || tool.owned)
}

/// Whether the node's newest fresh report observed after `after` confirms `tool`'s package is gone.
fn observed_absent_after(state: &AppState, tool: &Tool, after: DateTime<Utc>) -> bool {
    state
        .node_states
        .fresh(&tool.node, Utc::now())
        .filter(|s| s.observed_at > after)
        .is_some_and(|s| {
            s.tools
                .get(&tool.manager)
                .is_some_and(|pkgs| !pkgs.contains_key(&tool.package))
        })
}

/// Ported from Orbit's `StartToolOperationAction::unsettledRemoval`: a removal that is still in
/// flight (`status == "removing"` or an open `tool.remove` Operation) or whose sent order timed
/// out without post-timeout proof that the package is gone. Refusing with `tool.removal_unsettled`
/// neither removes a possible replacement package nor silently drops the claim.
async fn check_removal_settled(state: &AppState, tool: &Tool) -> ApiResult<()> {
    let timed_out_unconfirmed = tool.withdrawn()
        && tool.error_code.as_deref() == Some("operation.timed_out")
        && !observed_absent_after(state, tool, tool.updated_at);
    if tool.status == "removing" || timed_out_unconfirmed || tdb::has_open_removal(tool.id).await? {
        return Err(refuse(
            "tool.removal_unsettled",
            format!(
                "tool {} has an unsettled removal; wait for the node to confirm its state",
                tool.id
            ),
        ));
    }
    Ok(())
}

/// The deb822 `.sources` text the agent writes for `definition` pointing at `keyring_path`
/// (`crates/agent/src/executor/tools/repository.rs::Repository::sources`).
fn expected_sources(definition: &Value, keyring_path: &str) -> Option<String> {
    let join = |key: &str| -> Option<String> {
        let items: Vec<&str> = definition[key]
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()?;
        Some(items.join(" "))
    };
    let mut text = format!(
        "Types: deb\nURIs: {}\nSuites: {}\nComponents: {}\n",
        join("uris")?,
        join("suites")?,
        join("components")?,
    );
    if let Some(arch) = definition.get("architectures").and_then(Value::as_array)
        && !arch.is_empty()
    {
        let list: Vec<&str> = arch.iter().map(Value::as_str).collect::<Option<_>>()?;
        text.push_str(&format!("Architectures: {}\n", list.join(" ")));
    }
    text.push_str(&format!("Signed-By: {keyring_path}\n"));
    Some(text)
}

/// The primary key fingerprints in a binary OpenPGP keyring, as `gpg --show-keys` names them:
/// version 4 keys by SHA-1, version 6 keys by SHA-256 (RFC 9580 section 5.5.4). Ported from
/// Orbit's `App\Domain\Tools\OpenPgpPrimaryKeys::fingerprints`.
fn openpgp_primary_fingerprints(keyring: &[u8]) -> Vec<String> {
    let mut fingerprints = Vec::new();
    let mut offset = 0;
    while offset < keyring.len() {
        let header = keyring[offset];
        if header & 0x80 == 0 {
            return Vec::new();
        }
        let (tag, size, next) = if header & 0x40 != 0 {
            let tag = header & 0x3F;
            let Some((size, next)) = openpgp_new_length(keyring, offset + 1) else {
                return Vec::new();
            };
            (tag, size, next)
        } else {
            let tag = (header >> 2) & 0x0F;
            let len_bytes = match header & 0x03 {
                0 => 1,
                1 => 2,
                2 => 4,
                _ => return Vec::new(),
            };
            let start = offset + 1;
            if start + len_bytes > keyring.len() {
                return Vec::new();
            }
            let size = keyring[start..start + len_bytes]
                .iter()
                .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
            (tag, size, start + len_bytes)
        };
        let Some(end) = next.checked_add(size) else {
            return Vec::new();
        };
        if end > keyring.len() {
            return Vec::new();
        }
        let body = &keyring[next..end];
        offset = end;
        if tag != 6 {
            continue;
        }
        let version = body.first().copied().unwrap_or(0);
        let fp = match version {
            4 => {
                let Ok(len) = u16::try_from(size) else {
                    return Vec::new();
                };
                let mut h = sha1_smol::Sha1::new();
                h.update(&[0x99]);
                h.update(&len.to_be_bytes());
                h.update(body);
                data_encoding::HEXUPPER.encode(&h.digest().bytes())
            }
            6 => {
                let Ok(len) = u32::try_from(size) else {
                    return Vec::new();
                };
                use sha2::{Digest as _, Sha256};
                let mut h = Sha256::new();
                h.update([0x9B]);
                h.update(len.to_be_bytes());
                h.update(body);
                data_encoding::HEXUPPER.encode(&h.finalize())
            }
            _ => return Vec::new(),
        };
        fingerprints.push(fp);
    }
    fingerprints
}

fn openpgp_new_length(keyring: &[u8], offset: usize) -> Option<(usize, usize)> {
    let &first = keyring.get(offset)?;
    match first {
        0..=191 => Some((usize::from(first), offset + 1)),
        192..=223 => {
            let &second = keyring.get(offset + 1)?;
            Some((
                ((usize::from(first) - 192) << 8) + usize::from(second) + 192,
                offset + 2,
            ))
        }
        255 => {
            let bytes: [u8; 4] = keyring.get(offset + 1..offset + 5)?.try_into().ok()?;
            Some((usize::try_from(u32::from_be_bytes(bytes)).ok()?, offset + 5))
        }
        _ => None,
    }
}

/// Ported from Orbit's `ToolAdoption::repositoryMatches()`: the node's observed deb822 `.sources`
/// file and `.gpg` keyring must match `repo`'s stored definition and signing key fingerprint.
fn repository_matches(observed: &NodeState, prefix: &str, repo: &AptRepository) -> bool {
    let tag = format!("{prefix}-{}", repo.name);
    let sources_path = format!("/etc/apt/sources.list.d/{tag}.sources");
    let keyring_path = format!("/etc/apt/keyrings/{tag}.gpg");
    let Some(expected_source) = expected_sources(&repo.definition, &keyring_path) else {
        return false;
    };
    let Some(expected_fp) = repo.definition["signing_key"]["fingerprint"].as_str() else {
        return false;
    };
    let decode = |path: &str| {
        observed
            .apt_files
            .get(path)
            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
    };
    let Some(actual_source) = decode(&sources_path) else {
        return false;
    };
    if actual_source != expected_source.as_bytes() {
        return false;
    }
    let Some(keyring) = decode(&keyring_path) else {
        return false;
    };
    openpgp_primary_fingerprints(&keyring) == [expected_fp]
}

/// A Debian package name, as the agent takes it.
pub(crate) fn valid_package(name: &str) -> bool {
    (2..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
        && name.bytes().any(|b| b.is_ascii_lowercase())
}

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

fn check_release(release: &Release, core: bool) -> ApiResult<()> {
    let bad = |what: &str| Err(invalid("tool.release_invalid", format!("release: {what}")));
    if !valid_https(&release.url) {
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
    desired_version: Option<&str>,
    release: Option<&Release>,
) -> ApiResult<()> {
    match manager {
        "apt" => {
            if release.is_some() {
                return Err(invalid(
                    "tool.package_invalid",
                    "release is for the release and agent managers",
                ));
            }
            if desired_version.is_some_and(|v| !valid_apt_version(v)) {
                return Err(invalid("tool.package_invalid", "desired_version"));
            }
            Ok(())
        }
        _ => {
            let core = manager == tdb::AGENT_MANAGER;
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

/// A JSON object body with only known fields.
fn body<T: for<'de> Deserialize<'de>>(bytes: &Bytes) -> ApiResult<T> {
    serde_json::from_slice(bytes).map_err(|e| ApiError::validation(format!("invalid body: {e}")))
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
        .ok_or_else(|| ApiError::validation(format!("{what}: must be a positive integer")))
}

async fn find_tool(raw: &str) -> ApiResult<Tool> {
    let id = id(raw, "tool")?;
    tdb::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("tool {id} not found")))
}

async fn require_node(name: &str) -> ApiResult<db::Node> {
    db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

fn hold(state: &AppState, node: &str) -> ApiResult<Claim> {
    state.node_locks.claim(&[node.to_owned()]).map_err(|busy| {
        ApiError::conflict("node.busy", format!("another Operation holds node {busy}"))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeQuery {
    node: String,
}

// ---- tools ----

async fn list(query: Result<Query<NodeQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    require_node(&q.node).await?;
    let tools: Vec<Value> = tdb::list(&q.node).await?.iter().map(view).collect();
    Ok(data(tools))
}

async fn show(Path(raw): Path<String>) -> ApiResult {
    let tool = find_tool(&raw).await?;
    let mut out = view(&tool);
    out["processes"] = json!(tdb::dependents(tool.id).await?);
    Ok(data(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallBody {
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
}

/// Checks the manager, node eligibility and package of a new Tool.
fn check_new(node: &db::Node, manager: &str, package: &str) -> ApiResult<()> {
    if manager == tdb::AGENT_MANAGER {
        return Err(refuse(
            "tool.core",
            "every node has the agent Tool; set its version with tool:update",
        ));
    }
    check_manager(node, manager)?;
    if !valid_package(package) {
        return Err(invalid("tool.package_invalid", "package"));
    }
    Ok(())
}

async fn install(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: InstallBody = body(&bytes)?;
    let node = require_node(&b.node).await?;
    check_new(&node, &b.manager, &b.package)?;
    check_pin(&b.manager, b.desired_version.as_deref(), b.release.as_ref())?;
    check_reserved(&state, &b.node, &b.manager, &b.package)?;
    let existing = tdb::find(&b.node, &b.manager, &b.package).await?;
    if let Some(t) = &existing
        && !retryable(t, "install")
    {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot be installed in this state",
                t.id, t.status
            ),
        ));
    }
    let constraint = kept_constraint(existing.as_ref(), b.version_constraint.as_deref())?;
    check_constraint(&b.manager, constraint, b.desired_version.as_deref())?;
    let repository = match &b.repository {
        Some(name) => Some(usable_repository(&b.node, &b.manager, name).await?),
        None => None,
    };
    let claim = hold(&state, &b.node)?;
    // An installed Tool installed again comes back to its last confirmed intent when a Process check rolls it back.
    let previous = tdb::find(&b.node, &b.manager, &b.package)
        .await?
        .and_then(|t| t.rollback_intent());
    let now = Utc::now();
    let tool = super::transaction(async || {
        let id = match tdb::find(&b.node, &b.manager, &b.package).await? {
            Some(t) if !retryable(&t, "install") => {
                return Err(refuse(
                    "tool.state_invalid",
                    format!(
                        "tool {} is {} and cannot be installed in this state",
                        t.id, t.status
                    ),
                ));
            }
            Some(t) => {
                let status = if t.status == "installed" {
                    "updating"
                } else {
                    "installing"
                };
                tdb::set_intent(
                    t.id,
                    b.desired_version.as_deref(),
                    repository.as_ref().map(|r| r.id),
                    b.release.as_ref(),
                    status,
                    now,
                )
                .await?;
                tdb::set_constraint(t.id, constraint).await?;
                t.id
            }
            None => {
                tdb::insert(
                    &NewTool {
                        node: &b.node,
                        manager: &b.manager,
                        package: &b.package,
                        desired_version: b.desired_version.as_deref(),
                        version_constraint: constraint,
                        apt_repository_id: repository.as_ref().map(|r| r.id),
                        release: b.release.as_ref(),
                        status: "installing",
                        installed_version: None,
                        owned: false,
                    },
                    now,
                )
                .await?
                .id
            }
        };
        Ok(id)
    })
    .await?;
    let input = json!({"tool_id": tool, "manager": b.manager, "package": b.package,
        "desired_version": b.desired_version, "version_constraint": constraint, "repository": b.repository,
        "previous": previous});
    let op = operations::start(&state, &b.node, jobs::INSTALL, input, move |s| {
        jobs::write(s, tool, "install", previous, claim)
    })
    .await?;
    Ok(accepted(op))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    #[serde(default, deserialize_with = "double")]
    desired_version: Option<Option<String>>,
    #[serde(default, deserialize_with = "double")]
    repository: Option<Option<String>>,
    #[serde(default)]
    release: Option<Release>,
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
    let node = require_node(&tool.node).await?;
    check_manager(&node, &tool.manager)?;
    let desired = b.desired_version.unwrap_or(tool.desired_version.clone());
    let release = b.release.or(tool.release.clone());
    check_pin(&tool.manager, desired.as_deref(), release.as_ref())?;
    check_reserved(&state, &tool.node, &tool.manager, &tool.package)?;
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
    // An update moves an owned, installed package (or retries a failed update); a first install
    // that never finished runs as an install again.
    let check_updatable = |t: &Tool| -> ApiResult<()> {
        if !retryable(t, "update") {
            return Err(refuse(
                "tool.state_invalid",
                format!(
                    "tool {} is {} and Orbit does not own an installed package",
                    t.id, t.status
                ),
            ));
        }
        Ok(())
    };
    check_updatable(&tool)?;
    let claim = hold(&state, &tool.node)?;
    let tool = tdb::get(tool.id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("tool {} not found", tool.id)))?;
    check_updatable(&tool)?;
    let previous = tool.rollback_intent();
    tdb::set_intent(
        tool.id,
        desired.as_deref(),
        repository.as_ref().map(|r| r.id),
        release.as_ref(),
        "updating",
        Utc::now(),
    )
    .await?;
    let input = json!({"tool_id": tool.id, "manager": tool.manager, "package": tool.package,
        "desired_version": desired, "repository": repository_name, "previous": previous});
    let id = tool.id;
    let op = operations::start(&state, &tool.node, jobs::UPDATE, input, move |s| {
        jobs::write(s, id, "update", previous, claim)
    })
    .await?;
    Ok(accepted(op))
}

async fn remove(state: Inject<AppState>, Path(raw): Path<String>) -> ApiResult<Response> {
    let tool = find_tool(&raw).await?;
    if tool.is_core() {
        return Err(refuse(
            "tool.core",
            "the agent Tool cannot be removed or turned off",
        ));
    }
    let node = require_node(&tool.node).await?;
    check_manager(&node, &tool.manager)?;
    check_removal_settled(&state, &tool).await?;
    if !retryable(&tool, "remove") {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot be removed in this state",
                tool.id, tool.status
            ),
        ));
    }
    let processes = tdb::dependents(tool.id).await?;
    if !processes.is_empty() {
        return Err(refuse(
            "tool.in_use",
            format!("Processes {processes:?} run this Tool; remove them first"),
        ));
    }
    let claim = hold(&state, &tool.node)?;
    let tool = tdb::get(tool.id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("tool {} not found", tool.id)))?;
    check_removal_settled(&state, &tool).await?;
    if !retryable(&tool, "remove") {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot be removed in this state",
                tool.id, tool.status
            ),
        ));
    }
    // A reserved package — or a timed-out removal whose package the node now confirms absent — is
    // only given up: the agent forgets the record and never removes the package (Orbit's relinquish).
    let confirmed_gone = tool.withdrawn()
        && tool.error_code.as_deref() == Some("operation.timed_out")
        && observed_absent_after(&state, &tool, tool.updated_at);
    if tool.owned
        && (confirmed_gone
            || reserved_code(&state, &tool.node, &tool.manager, &tool.package).is_some())
    {
        tdb::relinquish(tool.id).await?;
    }
    tdb::set_status(tool.id, "removing", Utc::now()).await?;
    let input = json!({"tool_id": tool.id, "manager": tool.manager, "package": tool.package});
    let id = tool.id;
    let op = operations::start(&state, &tool.node, jobs::REMOVE, input, move |s| {
        jobs::remove(s, id, claim)
    })
    .await?;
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
    let tools = tdb::list(&node).await?;
    let chosen: Vec<&Tool> = match &b.tool_ids {
        Some(ids) if ids.is_empty() => {
            return Err(ApiError::validation(
                "tool_ids: must name at least one Tool",
            ));
        }
        Some(ids) => {
            let mut chosen = Vec::new();
            for id in ids {
                let t = tools.iter().find(|t| t.id == *id).ok_or_else(|| {
                    ApiError::validation(format!("tool_ids: tool {id} is not on node {node}"))
                })?;
                if t.is_core() && t.release.is_none() {
                    return Err(invalid(
                        "tool.release_invalid",
                        "the agent Tool has no pinned version; set one with tool:update",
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
    let ids: Vec<i64> = chosen.iter().map(|t| t.id).collect();
    let claim = hold(&state, &node)?;
    let input = json!({"tool_ids": ids});
    let n = node.clone();
    let op = operations::start(&state, &node, jobs::CONVERGE, input, move |s| {
        jobs::converge(s, n, ids, claim)
    })
    .await?;
    Ok(accepted(op))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AdoptBody {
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
    check_new(&node, &b.manager, &b.package)?;
    if b.manager != "apt" {
        return Err(refuse(
            "tool.adoption_unsupported",
            "only apt packages can be adopted; install a release Tool",
        ));
    }
    check_pin(&b.manager, b.desired_version.as_deref(), None)?;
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
    let existing = tdb::find(&b.node, &b.manager, &b.package).await?;
    if let Some(t) = &existing
        && !retryable(t, "adopt")
    {
        return Err(refuse(
            "tool.state_invalid",
            format!(
                "tool {} is {} and cannot be adopted in this state",
                t.id, t.status
            ),
        ));
    }
    let constraint = kept_constraint(existing.as_ref(), b.version_constraint.as_deref())?;
    let checked = check_constraint(&b.manager, constraint, b.desired_version.as_deref())?;
    let repository = match &b.repository {
        Some(name) => Some(usable_repository(&b.node, &b.manager, name).await?),
        None => None,
    };
    let node_state = state
        .node_states
        .fresh(&b.node, Utc::now())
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
    let _claim = hold(&state, &b.node)?;
    let now = Utc::now();
    let (tool, outcome) = super::transaction(async || {
        let repo = repository.as_ref().map(|r| r.id);
        match tdb::find(&b.node, &b.manager, &b.package).await? {
            Some(t) if !retryable(&t, "adopt") => Err(refuse(
                "tool.state_invalid",
                format!(
                    "tool {} is {} and cannot be adopted in this state",
                    t.id, t.status
                ),
            )),
            Some(t) => {
                let outcome = if t.status == "installed" && t.owned {
                    "unchanged"
                } else {
                    "applied"
                };
                tdb::adopt(t.id, b.desired_version.as_deref(), repo, &version, now).await?;
                tdb::set_constraint(t.id, constraint).await?;
                Ok((t.id, outcome))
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
                Ok((t.id, "applied"))
            }
        }
    })
    .await?;
    let tool = tdb::get(tool).await?.expect("adopted tool");
    let mut out = view(&tool);
    out["outcome"] = json!(outcome);
    let online = operations::is_online(node.last_seen, now);
    Ok((
        StatusCode::CREATED,
        data(json!({"tool": out, "agent": {"online": online, "last_seen": node.last_seen}})),
    )
        .into_response())
}

/// Asks the node's agent `kind` and answers what it reports.
async fn ask(state: &AppState, node: &str, kind: &str, failed: &'static str) -> ApiResult {
    require_node(node).await?;
    operations::require_online(state, node)
        .await
        .map_err(|m| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "node.unavailable", m))?;
    let out = operations::send_action(state, node, kind, json!({}))
        .await
        .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, failed, m))?;
    let mut out = out;
    out["node"] = json!(node);
    Ok(data(out))
}

/// tool:scan: each Tool Manager's installed packages on the node. Registers nothing.
async fn scan(
    state: Inject<AppState>,
    query: Result<Query<NodeQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    ask(&state, &q.node, action::TOOL_SCAN, "tool.scan_failed").await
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

/// The Tool a Process names with `tool`: its id, or its package on the Process's node. `null` or absent names none. Only a
/// systemd Process runs a Tool: a docker Process upgrades through its image. The agent Tool restarts its own unit.
pub(crate) async fn process_tool(
    node: &str,
    runtime: &str,
    raw: Option<&Value>,
) -> ApiResult<Option<i64>> {
    let field = |m: String| ApiError::validation(format!("tool: {m}"));
    let tool = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(_) if runtime != "systemd" => {
            return Err(field(
                "only a systemd Process runs a Tool; a docker Process upgrades through its image"
                    .into(),
            ));
        }
        Some(Value::Number(n)) => {
            let id = n
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| field("must be a Tool id or package".into()))?;
            tdb::get(id)
                .await?
                .ok_or_else(|| field(format!("tool {id} not found")))?
        }
        Some(Value::String(package)) if valid_package(package) => {
            let mut found: Vec<Tool> = tdb::list(node)
                .await?
                .into_iter()
                .filter(|t| t.package == *package)
                .collect();
            match found.len() {
                0 => return Err(field(format!("node {node} has no Tool {package}"))),
                1 => found.remove(0),
                _ => {
                    return Err(field(format!(
                        "node {node} has more than one Tool {package}; name it by id"
                    )));
                }
            }
        }
        Some(_) => return Err(field("must be a Tool id or package".into())),
    };
    if tool.node != node {
        return Err(field(format!(
            "tool {} is on node {}, not on the Process's node {node}",
            tool.id, tool.node
        )));
    }
    if tool.is_core() {
        return Err(field("the agent Tool restarts its own unit".into()));
    }
    if tool.is_removing() {
        return Err(field(format!("tool {} is being removed", tool.id)));
    }
    Ok(Some(tool.id))
}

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
        && (a.login.is_empty()
            || a.password.is_empty()
            || a.login.len() > 255
            || a.password.len() > 1024
            || a.login.contains(char::is_whitespace)
            || a.password.contains(['\n', '\r', '\0']))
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

async fn repository_add(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: RepositoryBody = body(&bytes)?;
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
    let claim = hold(&state, &b.node)?;
    let repo = super::transaction(async || {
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
        if let Some(same) = existing.iter().find(|r| r.name == b.name)
            && same.definition != definition
        {
            return Err(refuse(
                "tool.repository_conflict",
                "the node has this repository with another definition: remove it, then add it again",
            ));
        }
        Ok(tdb::upsert_repository(&b.node, &b.name, &definition, auth.clone(), Utc::now()).await?)
    })
    .await?;
    let input = json!({"repository_id": repo.id, "name": repo.name});
    let id = repo.id;
    let op = operations::start(&state, &b.node, jobs::APT_REPOSITORY_ADD, input, move |s| {
        jobs::apt_repository_add(s, id, claim)
    })
    .await?;
    Ok(accepted(op))
}

async fn repository_remove(
    state: Inject<AppState>,
    Path(raw): Path<String>,
) -> ApiResult<Response> {
    let repo = find_repository(&raw).await?;
    let node = require_node(&repo.node).await?;
    check_manager(&node, "apt")?;
    if repo.tool_count > 0 {
        return Err(refuse(
            "tool.repository_in_use",
            "Tools reference this apt repository: remove them first",
        ));
    }
    let claim = hold(&state, &repo.node)?;
    tdb::set_repository_status(repo.id, "removing", None, Utc::now()).await?;
    let input = json!({"repository_id": repo.id, "name": repo.name});
    let id = repo.id;
    let op = operations::start(
        &state,
        &repo.node,
        jobs::APT_REPOSITORY_REMOVE,
        input,
        move |s| jobs::apt_repository_remove(s, id, claim),
    )
    .await?;
    Ok(accepted(op))
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
