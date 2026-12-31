//! Node routes: nodes, their roles, and a debug route to send an agent an action.

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{ConnectInfo, Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::{container::Inject, http::middleware::Timeout};
use orbit_hub_core::bus_link::CertifyError;
use orbit_proto::node_key::Certify;
use orbit_proto::{
    ROLES, action, is_mutable_role, is_role, is_singleton_role, ownership_name, roles_conflict,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor,
    node_settings::{TERMINAL_PLATFORMS, TERMINAL_SWITCH, object, opt_string},
    page, page_limit,
};
use crate::{
    AppState, access,
    bootstrap::{self, Target},
    bus_link, converge, db, nats_auth,
    operations::{self, kind},
    ssh::{self, Endpoint},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("node:list", "/nodes", list);
    route
        .post("node:add", "/nodes", add)
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
    route.get("node:whoami", "/nodes/whoami", whoami);
    route.post("node:self-enroll", "/nodes/whoami/enroll", self_enroll);
    route.http_only("node:self-enroll");
    route.post(
        "node:bus-certificate",
        "/nodes/bus-certificate",
        bus_certificate,
    );
    route.http_only("node:bus-certificate");
    route.get("node:show", "/nodes/{node}", show);
    route.get("doctor", "/nodes/{node}/doctor", show);
    route
        .delete("node:remove", "/nodes/{node}", remove)
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
    route.delete("node:agent:remove", "/nodes/{node}/agent", remove_agent);
    route.get("node:role:list", "/nodes/{node}/roles", role_list);
    route.post("node:role:add", "/nodes/{node}/roles", role_add);
    route.delete(
        "node:role:remove",
        "/nodes/{node}/roles/{role}",
        role_remove,
    );
    route.post(
        "node:pool:expand",
        "/nodes/{node}/pools/expand",
        pool_expand,
    );
    route.post("node:action", "/nodes/{node}/actions", run_action);
    route.post("node:credentials", "/nodes/{node}/credentials", credentials);
    route.http_only("node:credentials");
}

/// Extra read-only data joined onto a [`db::Node`] when rendering the public Node API view.
pub(super) struct ViewContext<'a> {
    pub tools: &'a [db::tools::Tool],
    pub runtimes: Option<String>,
    pub conn: Option<&'a db::conn::NodeEnvironmentSummary>,
    pub detail: bool,
    pub fleet_root_ca: Option<&'a str>,
    pub approval: &'a db::provider_approval::Approval,
    pub task_slots_used: usize,
    /// [`crate::vpn::default_resolver`], the resolver of a node without an override.
    pub default_resolver: Option<std::net::Ipv4Addr>,
    /// [`crate::vpn::hub_destination`], the private destination every node's `hub.orbit` should resolve to.
    pub hub_destination: Option<std::net::Ipv4Addr>,
    /// [`rex_url`] for the caller.
    pub rex_url: Option<String>,
}

/// Where `caller` connects to the Remote Control Terminal of `node` now. It needs a direct grant to the node, also for the
/// node itself: that is what the node's allowlist holds, and Hub authority is not in it.
pub(super) async fn rex_url(
    state: &AppState,
    caller: &access::Caller,
    node: &db::Node,
) -> db::Result<Option<String>> {
    if !node.settings.serves_terminal() || !db::access::holds_grant(caller.node_id, node.id).await?
    {
        return Ok(None);
    }
    let wanted = converge::terminal_order(node).await?;
    let reported = state.node_states.reported(&node.name);
    Ok(converge::rex_url(
        &wanted,
        state.presence.of(node),
        reported.as_ref(),
    ))
}

/// A node as the API shows it, with its health word. `detail` adds the drift record: each item
/// compared with the node's newest report ([`converge::items`]).
pub(super) fn view(state: &AppState, n: db::Node, ctx: ViewContext<'_>) -> Value {
    let liveness = state.presence.of(&n);
    let newest = state.node_states.newest(&n.name);
    let agent = state.presence.last_agent(&n.name);
    // Observed health reads the bucket report alone: a converge receipt carries no broker observation.
    let reported = state.node_states.reported(&n.name);
    let wireguard = converge::wireguard_health(&n, liveness, reported.as_ref());
    let broker = converge::broker_health(&n, liveness, reported.as_ref(), state.broker.agent_url());
    let dns_resolution = converge::dns_resolution_health(&n, liveness, reported.as_ref());
    let private_route =
        converge::private_route_health(&n, liveness, reported.as_ref(), ctx.hub_destination);
    let mut desired = converge::desired(
        &n,
        ctx.tools,
        ctx.fleet_root_ca,
        ctx.approval.of(&n).as_ref(),
    );
    desired.runtimes = ctx.runtimes;
    let items = converge::items(&desired, newest.as_ref().map(|(s, _)| s), agent.as_ref());
    let mut out = json!({
        "id": n.id.to_string(),
        "name": n.name,
        "host": n.host,
        "roles": n.roles,
        "online": liveness.is_online(),
        "possibly_outdated": liveness.is_offline(),
        // The way that reaches the node now: none while it is offline, and none within its disconnect grace, when `online`
        // is still true.
        "transport": state.presence.transport(&n.name),
        "health": converge::health(liveness, &items),
        "reboot_required": newest.as_ref().map(|(report, _)| report.reboot_required),
        "kernel": newest.as_ref().and_then(|(report, _)| converge::kernel_observation(&n, report)),
        "time": newest.as_ref().and_then(|(report, _)| converge::time_observation(&n, report)),
        "dns": newest.as_ref().and_then(|(report, _)| converge::dns_observation(&n, report)),
        "wireguard": wireguard,
        "broker": broker,
        "dns_resolution": dns_resolution,
        "private_route": private_route,
        "ai_router_direct_ready": state.presence.ai_router_direct_ready(&n.name),
        "agent": liveness.agent_json(),
        "last_seen": state.presence.last_seen(&n.name),
        "version": n.version,
        "created_at": n.created_at,
        "nats_key": n.nats_key,
        "seal_key": n.seal_key,
        // What the agent last said it can do, and the Hub key it last said it pinned: an agent without `hub_key.pin`
        // cannot pin one, unlike one that has yet to.
        "capabilities": state.node_states.known_roles(&n.name).capabilities,
        "hub_public_key": state.presence.last_agent(&n.name).and_then(|agent| agent.hub_public_key),
        "platform": n.platform,
        "wireguard_public_key": n.wireguard_public_key,
        "wireguard_ip": n.wireguard_ip,
        "lan_ip": n.lan_ip,
        "dns_server": n
            .dns_server_override
            .as_deref()
            .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
            .or(ctx.default_resolver),
        "dns_server_override": n.dns_server_override,
        "login_user": n.login_user,
        "tags": n.tags,
        "settings": n.settings.without_retired(),
        "task_slots_used": ctx.task_slots_used,
        "conn": ctx.conn.map(|c| json!({
            "environment_id": c.environment_id,
            "label": c.label,
            "url": c.url,
            "is_primary_agent": c.is_primary_agent,
        })),
    });
    if let Some(problem) = newest
        .as_ref()
        .and_then(|(report, _)| report.conn_server_observation.as_ref()?.problem)
    {
        out["conn_server_problem"] = json!(problem);
    }
    // The provider CLIs the machine last reported, compared with the approved set. An offline machine's report is old.
    if let (Some(set), Some((report, at))) = (
        desired.provider_clis.as_ref(),
        newest
            .as_ref()
            .and_then(|(state, at)| state.provider_clis.as_ref().map(|r| (r, at))),
    ) {
        out["provider_clis"] = json!({
            "state": report.rollout(set),
            "approved": set.versions(),
            "active": report.active,
            "error_code": report.failed,
            "host": report.host,
            "reported_at": at,
            "possibly_outdated": liveness.is_offline(),
        });
    }
    if TERMINAL_PLATFORMS.contains(&n.platform.as_str()) {
        out["settings"]["remote_control_terminal"] = json!(n.settings.serves_terminal());
        if let Some(status) = reported.as_ref().and_then(|r| r.remote_control_terminal) {
            out["remote_control_terminal"] = json!(status);
        }
        if let Some(url) = ctx.rex_url {
            out["rex_url"] = json!(url);
        }
    }
    if n.platform == "macos" {
        out["settings"]["remote_control"] = json!(n.settings.remote_control.unwrap_or(false));
        out["settings"]["devices"] = json!(n.settings.offers_devices());
        out["settings"]["devices_allow_agents"] =
            json!(n.settings.devices_allow_agents.unwrap_or(false));
        if let Some(devices) = converge::device_platforms(&n, liveness, reported.as_ref()) {
            out["devices"] = json!(devices);
        }
        if let Some(status) = reported.and_then(|report| report.remote_control) {
            out["remote_control"] = json!(status);
        }
    }
    if ctx.detail {
        out["drift"] = json!({
            "reported_at": newest.as_ref().map(|(_, at)| at),
            "observed_at": newest.as_ref().map(|(s, _)| s.observed_at),
            "items": items,
        });
    }
    out
}

/// The answer that carries a node's new credentials: its nkey seed, shown this once. `node_seed` is its name whatever the
/// node connects over, and `nats_seed` the same seed under the name earlier agents and apps read. The
/// Hub keeps only the public key; the operator installs the seed on the node as the file
/// `ORBIT_NATS_CREDENTIALS` names (root, mode 0600).
fn with_credentials(status: StatusCode, data: Value, seed: &str) -> Response {
    (
        status,
        Json(json!({"data": data, "credentials": {"nats_seed": seed, "node_seed": seed}})),
    )
        .into_response()
}

pub use orbit_hub_core::api::valid_node_name as valid_name;

/// Admits a role a request names: one of the public names, so the Hub's role is `hub` alone.
pub fn check_role(role: &str) -> ApiResult<()> {
    let public = |role: &str| ownership_name(role) == role;
    if is_role(role) && public(role) {
        return Ok(());
    }
    let roles: Vec<&str> = ROLES.iter().copied().filter(|role| public(role)).collect();
    Err(ApiError::validation(
        "role",
        format!("unknown role {role}; roles are {}", roles.join(", ")),
    ))
}

/// The name `node` records the requested `role` under: the Hub's role may still have its former one.
fn recorded_role(node: &db::Node, role: String) -> String {
    node.roles
        .iter()
        .find(|held| ownership_name(&held.role) == role)
        .map_or(role, |held| held.role.clone())
}

/// Refuses generic post-enrollment mutation of protected roles (`vpn`), matching Orbit's
/// `NodeRolesController::guardMutable` and `AdmitNodeRoleOperationAction::guardMutable`
/// (HTTP 422 `validation.failed`).
pub fn check_role_mutable(role: &str) -> ApiResult<()> {
    if is_mutable_role(role) {
        Ok(())
    } else {
        Err(ApiError::validation(
            "role",
            format!("Role [{role}] is protected from generic mutation."),
        ))
    }
}

/// Refuses a `node:role:add` for a singleton role already held by another node (excluding `failed`
/// roles on nodes that never checked in). Matches Orbit's `AssignRoleAction::preflight` wrapped by
/// `NodeRolesController::store` (`NodeRoleValidationException`, HTTP 422 `validation.failed`).
async fn check_role_add_singleton(node: &str, role: &str) -> ApiResult<()> {
    if is_singleton_role(role)
        && let Some(holder) = db::other_role_holder(role, node).await?
    {
        return Err(ApiError::validation(
            "role",
            format!("Role [{role}] is already assigned to node [{holder}]."),
        ));
    }
    Ok(())
}

/// Refuses a `node:add` requesting a singleton role already held by another node (excluding `failed`
/// roles on nodes that never checked in). Matches Orbit's `NodeEnrollmentPolicy::prepare` ->
/// `AssignRoleAction::preflight` (`RoleAssignmentException`, HTTP 422 `node.role_conflict`).
async fn check_requested_roles_singleton(node: &str, roles: &[String]) -> ApiResult<()> {
    for role in roles {
        if is_singleton_role(role)
            && let Some(holder) = db::other_role_holder(role, node).await?
        {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                format!(
                    "Role [{}] is already assigned to node [{holder}].",
                    ownership_name(role)
                ),
            ));
        }
    }
    Ok(())
}

/// Refuses a role mutation while the role assignment itself is still `pending` or `removing`.
/// Matches Orbit's `409 node_role.claim_busy` (`AdmitNodeRoleOperationAction` / `roles.rs`).
fn claim_busy(role: &str, status: &str, removing: bool) -> ApiError {
    let role = ownership_name(role);
    let message = if removing {
        format!("Role [{role}] is {status}; remove it once that work ends or its claim is stale.")
    } else {
        format!("Role [{role}] is {status}; wait for that work to end before changing it.")
    };
    ApiError::conflict("node_role.claim_busy", message).with_details(json!({
        "role": role,
        "reason": "claim_active",
        "status": status,
    }))
}

/// Returns the first recorded role on the node that conflicts with `role`.
/// Every recorded status (`active`, `pending`, `removing`, `failed`) counts, matching Orbit's `AssignRoleAction`.
pub fn assigned_role_conflict<'a>(role: &str, assigned: &'a [db::Role]) -> Option<&'a str> {
    assigned
        .iter()
        .map(|r| r.role.as_str())
        .find(|&other| other != role && roles_conflict(role, other))
}

/// Refuses a `node:role:add` whose role conflicts with a role the node already holds or is installing.
/// Matches Orbit's `NodeRolesController::store` (`NodeRoleValidationException`, HTTP 422 `validation.failed`).
/// The Hub's role held under its other name is no conflict: adding it renames the role the node holds.
fn check_role_add_conflict(role: &str, assigned: &[db::Role]) -> ApiResult<()> {
    let former = orbit_proto::other_hub_role_name(role);
    if let Some(other) = assigned
        .iter()
        .map(|r| r.role.as_str())
        .find(|&other| Some(other) != former && roles_conflict(role, other))
    {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] conflicts with assigned role [{}].",
                ownership_name(other)
            ),
        ));
    }
    Ok(())
}

/// Refuses a `node:add` whose requested roles conflict with each other.
/// Matches Orbit's `NodeEnrollmentPolicy` / `AssignRoleAction::preflight` (`RoleAssignmentException`, HTTP 422, `node.role_conflict`).
fn check_requested_roles_conflict(roles: &[String]) -> ApiResult<()> {
    for role in roles {
        if let Some(other) = roles
            .iter()
            .find(|other| other.as_str() != role.as_str() && roles_conflict(role, other))
        {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                format!("Role [{role}] conflicts with requested role [{other}]."),
            ));
        }
    }
    Ok(())
}

/// `dns` runs next to the `vpn` hub: a `node:add` that asks for either role enrolls both. The partner goes last, so
/// the requested role is the one a singleton refusal names.
fn co_locate_dns(roles: &mut Vec<String>) {
    for (role, partner) in [("vpn", "dns"), ("dns", "vpn")] {
        if roles.iter().any(|r| r == role) && !roles.iter().any(|r| r == partner) {
            roles.push(partner.to_owned());
        }
    }
}

fn check_role_add_state(node: &str, role: &str, roles: &[db::Role]) -> ApiResult<()> {
    check_role_add_conflict(role, roles)?;
    if let Some(former) = orbit_proto::other_hub_role_name(role)
        && let Some(held) = roles.iter().find(|r| r.role == former)
        && matches!(held.status.as_str(), "pending" | "removing")
    {
        return Err(claim_busy(former, &held.status, false));
    }
    match roles
        .iter()
        .find(|r| r.role == role)
        .map(|r| r.status.as_str())
    {
        Some("active") => Err(ApiError::conflict(
            "role.exists",
            format!("node {node} already has role {role}"),
        )),
        Some(status @ ("pending" | "removing")) => Err(claim_busy(role, status, false)),
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    name: String,
    host: Option<String>,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    #[serde(default = "default_agent")]
    agent: bool,
    platform: Option<String>,
    #[serde(default = "default_ssh_port")]
    ssh_port: u16,
    /// root on a fresh node, as in Orbit's node add.
    #[serde(default = "default_ssh_user")]
    ssh_user: String,
    /// A key in the Hub's key folder; never a key itself.
    #[serde(default = "default_ssh_key")]
    ssh_key: String,
    ssh_host_fingerprint: Option<String>,
    #[serde(default = "default_login_user")]
    login_user: String,
    #[serde(default)]
    http_port: Option<u16>,
    #[serde(default)]
    https_port: Option<u16>,
    #[serde(default)]
    harden_ssh: Option<bool>,
    /// The HTTP proxy the node's Instance containers use: `http://<host>:<port>`.
    #[serde(default)]
    instance_proxy: Option<String>,
    /// Per-node role settings (`caddy_http_port`, `caddy_https_port`, `instance_project`,
    /// `instance_pool`, `zfs_parent_dataset`, `zfs_arc_max`, `release_pool_size`).
    #[serde(default, deserialize_with = "super::node_settings::request_settings")]
    settings: orbit_proto::RoleSettings,
    #[serde(default)]
    roles: Vec<String>,
}

fn default_agent() -> bool {
    true
}

fn default_ssh_port() -> u16 {
    22
}

fn default_ssh_user() -> String {
    "root".into()
}

fn default_ssh_key() -> String {
    "hub".into()
}

fn default_login_user() -> String {
    bootstrap::LOGIN_USER.into()
}

/// `http://<host>:<port>`: a host of letters, digits, `.` and `-` and a port from 1 to 65535. It goes into the
/// agent's config file as one line, so nothing else is allowed.
fn valid_proxy(proxy: &str) -> bool {
    let Some((host, port)) = proxy
        .strip_prefix("http://")
        .and_then(|rest| rest.rsplit_once(':'))
    else {
        return false;
    };
    (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && port.parse::<u16>().is_ok_and(|p| p > 0)
        && port.bytes().all(|b| b.is_ascii_digit())
}

async fn add(
    state: Inject<AppState>,
    body: Result<Json<AddBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(mut body) = body?;
    if !valid_name(&body.name) {
        return Err(ApiError::validation(
            "name",
            "name must be 1 to 63 letters, digits, - or _",
        ));
    }
    // The name was another node's when this request began.
    if crate::node_rename::outdated(&body.name) {
        return Err(ApiError::conflict(
            "node.exists",
            format!("node {} already exists", body.name),
        ));
    }
    let lan_ip = crate::lan::validate(body.lan_ip.as_deref())?;
    let network = access::WireGuardNetwork::configured();
    let wireguard_ip = network
        .address(body.wireguard_ip.as_deref().unwrap_or_default())
        .ok_or_else(|| {
            ApiError::validation(
                "wireguard_ip",
                "Enter a host address inside ORBIT_WIREGUARD_CIDR.",
            )
        })?;
    for (field, set) in [
        ("remote_control", body.settings.remote_control.is_some()),
        ("devices", body.settings.devices.is_some()),
        (
            "devices_allow_agents",
            body.settings.devices_allow_agents.is_some(),
        ),
    ] {
        if set {
            return Err(ApiError::validation(
                field,
                format!("Set {field} on a registered macOS node."),
            ));
        }
    }
    if !body.agent && body.settings.linux_architecture.is_some() {
        return Err(ApiError::validation(
            "settings.linux_architecture",
            "Only managed Linux enrollment selects a CPU architecture.",
        ));
    }
    if !body.agent {
        return add_without_agent(&state, body, wireguard_ip, lan_ip).await;
    }
    if body.platform.as_deref().is_some_and(|p| p != "linux") {
        return Err(ApiError::validation(
            "platform",
            "A node with an agent runs Linux.",
        ));
    }
    let host =
        body.host.as_deref().map(str::trim).ok_or_else(|| {
            ApiError::validation("host", "host is required for a node with an agent")
        })?;
    let wireguard_ip = wireguard_ip.to_string();
    let ssh_host_fingerprint = body.ssh_host_fingerprint.take().unwrap_or_default();
    Endpoint::new(host, body.ssh_port, &body.ssh_user)
        .map_err(|m| ApiError::validation("host", m))?;
    if !bootstrap::valid_key_name(&body.ssh_key) {
        return Err(ApiError::validation(
            "ssh_key",
            "ssh_key must name a key in the Hub's key folder",
        ));
    }
    if !ssh::valid_fingerprint(&ssh_host_fingerprint) {
        return Err(ApiError::validation(
            "ssh_host_fingerprint",
            "ssh_host_fingerprint must be SHA256:<base64>, as ssh-keygen -l prints it",
        ));
    }
    if !orbit_proto::is_login_user(&body.login_user) {
        return Err(ApiError::validation(
            "login_user",
            "login_user must be a Linux user name other than root",
        ));
    }
    if let (Some(top), Some(in_settings)) = (body.http_port, body.settings.caddy_http_port)
        && top != in_settings
    {
        return Err(ApiError::validation(
            "http_port",
            "http_port and settings.caddy_http_port must match when both are provided",
        ));
    }
    if let (Some(top), Some(in_settings)) = (body.https_port, body.settings.caddy_https_port)
        && top != in_settings
    {
        return Err(ApiError::validation(
            "https_port",
            "https_port and settings.caddy_https_port must match when both are provided",
        ));
    }
    if body.http_port == Some(0) || body.https_port == Some(0) {
        return Err(ApiError::validation(
            "http_port",
            "http_port and https_port must be two different ports",
        ));
    }
    let http_port = body
        .settings
        .caddy_http_port
        .or(body.http_port)
        .unwrap_or(orbit_proto::role_settings::DEFAULT_CADDY_HTTP_PORT);
    let https_port = body
        .settings
        .caddy_https_port
        .or(body.https_port)
        .unwrap_or(orbit_proto::role_settings::DEFAULT_CADDY_HTTPS_PORT);
    if http_port == 0 || https_port == 0 || http_port == https_port {
        return Err(ApiError::validation(
            "http_port",
            "http_port and https_port must be two different ports",
        ));
    }
    if http_port != orbit_proto::role_settings::DEFAULT_CADDY_HTTP_PORT {
        body.settings.caddy_http_port = Some(http_port);
    }
    if https_port != orbit_proto::role_settings::DEFAULT_CADDY_HTTPS_PORT {
        body.settings.caddy_https_port = Some(https_port);
    }
    body.settings = body.settings.without_retired();
    if let Err(err) = body.settings.validate() {
        return Err(ApiError::validation(err.field, err.message));
    }
    if let Some(proxy) = &body.instance_proxy
        && !valid_proxy(proxy)
    {
        return Err(ApiError::validation(
            "instance_proxy",
            "instance_proxy must be http://<host>:<port>, with no user, path or query",
        ));
    }
    for role in &body.roles {
        check_role(role)?;
    }
    // In request order with the co-located partner added, so a role that conflicts with that partner (`database`
    // next to `vpn`) is refused.
    let mut requested = body.roles.clone();
    co_locate_dns(&mut requested);
    check_requested_roles_conflict(&requested)?;
    let is_serving = state.is_serving_node(&body.name);
    // The serving host adopts an Agent with the roles it has: a requested role is the one it records, whatever its name.
    if is_serving && let Some(held) = db::get_node(&body.name).await? {
        for role in &mut body.roles {
            *role = recorded_role(&held, std::mem::take(role));
        }
    }
    body.roles.sort();
    body.roles.dedup();
    co_locate_dns(&mut body.roles);

    let harden_ssh = body.harden_ssh.unwrap_or(!is_serving);
    let now = Utc::now();
    let deadline = now + state.node_add_timeout;
    let target = Target {
        name: body.name,
        host: host.into(),
        ssh_port: body.ssh_port,
        ssh_user: body.ssh_user,
        ssh_key: body.ssh_key,
        ssh_host_fingerprint,
        login_user: body.login_user,
        http_port,
        https_port,
        harden_ssh,
        instance_proxy: body.instance_proxy,
        settings: body.settings,
        roles: body.roles,
    };
    // A struct of strings, numbers and booleans always serializes.
    let input = serde_json::to_value(&target).expect("node.add input serializes");
    let name = target.name.clone();
    ensure_no_node_claim(&state, std::slice::from_ref(&name)).await?;
    // node.add issues the node's NATS key and installs its seed over SSH. A node that never
    // checked in (no heartbeat, seal key, or version, no active role, no WireGuard key, Linux
    // platform) can be re-enrolled in place (ported from Orbit's `ProvisionNodeRequest`), and the
    // serving host's existing agentless record can adopt Orbit Agent in place.
    let (op, revoke_old_identity) = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&name)).await?;
        let existing = check_enrollment(&state, &name, &wireguard_ip, &target.roles).await?;
        let revoke_old = existing
            .as_ref()
            .is_some_and(|e| e.wireguard_ip.as_deref() != Some(&wireguard_ip));
        // The Operation holds the node's identity, so a new node has to have one first.
        if existing.is_none()
            && !db::insert_node_with_settings(
                &name,
                host,
                &target.roles,
                &target.settings,
                Some(&wireguard_ip),
                now,
            )
            .await?
        {
            return Err(ApiError::conflict(
                "node.exists",
                format!("node {name} already exists"),
            ));
        }
        let op = operations::record(&name, kind::NODE_ADD, input.clone()).await?;
        if !revoke_old {
            if existing.is_some() && is_serving {
                db::prepare_serving_adoption(&name, &target.roles, &target.settings, now).await?;
            } else if existing.is_some() {
                db::reenroll_node_with_settings(
                    &name,
                    host,
                    &target.roles,
                    &target.settings,
                    Some(&wireguard_ip),
                    now,
                )
                .await?;
            }
            if let Some(lan_ip) = lan_ip {
                db::node_settings::set_lan_ip(&name, Some(lan_ip)).await?;
            }
            db::node_settings::set_login_user(&name, Some(&target.login_user)).await?;
        }
        Ok((op, revoke_old))
    })
    .await?;
    if revoke_old_identity && op.status == db::Status::Running {
        let result: ApiResult<()> = async {
            let _access_claim = state.locks.claim_revoking([name.as_str()]).await?;
            access::revoke_identity(&state, &name, access::Revocation::Identity).await?;
            super::transaction(async || {
                db::reenroll_node_with_settings(
                    &name,
                    host,
                    &target.roles,
                    &target.settings,
                    Some(&wireguard_ip),
                    now,
                )
                .await?;
                if let Some(lan_ip) = lan_ip {
                    db::node_settings::set_lan_ip(&name, Some(lan_ip)).await?;
                }
                db::node_settings::set_login_user(&name, Some(&target.login_user)).await?;
                Ok(())
            })
            .await
        }
        .await;
        if let Err(error) = result {
            abort_unstarted_operation(&state, op.id).await;
            return Err(error);
        }
        state.reconcile_terminals(None);
        operations::run(&state, op.clone(), move |s| async move {
            operations::node_add(s, target, now, deadline).await
        });
    } else if revoke_old_identity {
        let host_owned = host.to_owned();
        let wg_ip = wireguard_ip.clone();
        operations::run(&state, op.clone(), move |s| async move {
            let _access_claim = s
                .locks
                .claim_revoking([name.as_str()])
                .await
                .map_err(|e| operations::JobError::coded(e.code, e.message))?;
            access::revoke_identity(&s, &name, access::Revocation::Identity)
                .await
                .map_err(|e| operations::JobError::coded(e.code, e.message))?;
            super::transaction(async || {
                db::reenroll_node_with_settings(
                    &name,
                    &host_owned,
                    &target.roles,
                    &target.settings,
                    Some(&wg_ip),
                    now,
                )
                .await?;
                if let Some(lan_ip) = lan_ip {
                    db::node_settings::set_lan_ip(&name, Some(lan_ip)).await?;
                }
                db::node_settings::set_login_user(&name, Some(&target.login_user)).await?;
                Ok(())
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?;
            s.reconcile_terminals(None);
            operations::node_add(s, target, now, deadline).await
        });
    } else {
        operations::run(&state, op.clone(), move |s| async move {
            operations::node_add(s, target, now, deadline).await
        });
    }
    Ok(accepted(op))
}

async fn check_enrollment(
    state: &AppState,
    name: &str,
    wireguard_ip: &str,
    roles: &[String],
) -> ApiResult<Option<db::Node>> {
    ensure_no_running_node_operation(name).await?;
    let is_serving = state.is_serving_node(name);
    let existing = db::get_node(name).await?;
    if let Some(ref node) = existing {
        let allowed = if is_serving {
            node.can_adopt_serving()
        } else {
            node.can_reenroll()
        };
        if !allowed {
            return Err(ApiError::conflict(
                "node.exists",
                format!("node {name} already exists"),
            ));
        }
        if is_serving {
            for role in roles {
                if let Some(other) = assigned_role_conflict(role, &node.roles) {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "node.role_conflict",
                        format!(
                            "Role [{}] conflicts with assigned role [{}].",
                            ownership_name(role),
                            ownership_name(other)
                        ),
                    ));
                }
            }
        }
    }
    let existing_address = existing
        .as_ref()
        .and_then(|node| node.wireguard_ip.as_deref());
    if is_serving && existing_address != Some(wireguard_ip) {
        return Err(ApiError::conflict(
            "node.serving_host",
            "The serving host's address is configured by the Hub.",
        ));
    }
    check_address_available(name, wireguard_ip).await?;
    check_requested_roles_singleton(name, roles).await?;
    if db::node_removal::claimed(name).await? {
        return Err(ApiError::conflict(
            "node.removing",
            format!("Node {name} is being removed."),
        ));
    }
    Ok(existing)
}

pub(super) async fn check_address_available(node: &str, address: &str) -> ApiResult<()> {
    if let Some(holder) = db::access::node_at(address).await?
        && holder.name != node
    {
        return Err(ApiError::conflict(
            "node.wireguard_ip_taken",
            format!(
                "WireGuard address {address} belongs to node {}",
                holder.name
            ),
        ));
    }
    if db::vpn::peer_at(address)
        .await?
        .is_some_and(|peer| peer != node)
        || db::vpn::peer(node)
            .await?
            .is_some_and(|peer| peer.address.to_string() != address)
        || db::vpn::settings().await?.is_some_and(|settings| {
            let hub_ip = settings.address.split_once('/').map(|(ip, _)| ip);
            let hub = settings.hub_node.as_deref();
            hub.is_some() && (hub == Some(node)) != (hub_ip == Some(address))
        })
    {
        return Err(ApiError::conflict(
            "node.wireguard_ip_taken",
            "The WireGuard address conflicts with a staged VPN peer or hub.",
        ));
    }
    let waiting = db::address_waits::waiting(address, node).await?;
    if !waiting.is_empty() {
        let message = db::address_waits::held(address, &waiting);
        return Err(ApiError::conflict("node.wireguard_ip_held", message)
            .with_details(json!({"address": address, "waiting_nodes": waiting})));
    }
    Ok(())
}

async fn add_without_agent(
    state: &AppState,
    body: AddBody,
    ip: std::net::IpAddr,
    lan_ip: Option<std::net::Ipv4Addr>,
) -> ApiResult<Response> {
    if !body.roles.is_empty() {
        return Err(ApiError::validation(
            "roles",
            "A node without an agent takes no roles.",
        ));
    }
    if body
        .host
        .as_deref()
        .is_some_and(|host| access::WireGuardNetwork::configured().address(host) != Some(ip))
    {
        return Err(ApiError::validation(
            "host",
            "A node without an agent is reached at its wireguard_ip.",
        ));
    }
    let platform = body.platform.as_deref().unwrap_or("linux");
    if !super::node_settings::PLATFORMS.contains(&platform) {
        return Err(ApiError::validation(
            "platform",
            "Choose linux, macos, ios or ipados.",
        ));
    }
    let ip = ip.to_string();
    let _access_claim = state.locks.claim_revoking([body.name.as_str()]).await?;
    let node = super::transaction(async || {
        check_address_available(&body.name, &ip).await?;
        if !db::access::insert_operator_node(&body.name, &ip, platform, Utc::now()).await? {
            return Err(ApiError::conflict(
                "node.exists",
                format!("node {} already exists", body.name),
            ));
        }
        if let Some(lan_ip) = lan_ip {
            db::node_settings::set_lan_ip(&body.name, Some(lan_ip)).await?;
        }
        crate::vpn::adopt_peer(&body.name).await?;
        find_node(&body.name).await
    })
    .await?;
    bus_link::reidentified(state, &node.name).await;
    crate::vpn::refresh(state).await;
    let default_resolver = crate::vpn::default_resolver().await?;
    let hub_destination = crate::vpn::hub_destination(state).await?;
    Ok((
        StatusCode::CREATED,
        data(view(
            state,
            node,
            ViewContext {
                tools: &[],
                runtimes: None,
                conn: None,
                detail: false,
                fleet_root_ca: None,
                approval: &db::provider_approval::load().await?,
                task_slots_used: 0,
                default_resolver,
                hub_destination,
                rex_url: None,
            },
        )),
    )
        .into_response())
}

/// Refuses re-keying credentials on a node that is not an active, managed Linux node with a
/// recorded agent verifier (has checked in and holds a NATS key), matching Orbit's
/// `RustNodeAgentRekey::admit` (`ManagedNodeEligibility::allows` + recorded agent verifier,
/// HTTP 409 `node.agent_rekey_ineligible`).
fn check_agent_rekey_eligible(node: &db::Node) -> ApiResult<()> {
    if node.platform == "linux" && node.has_checked_in() && node.nats_key.is_some() {
        Ok(())
    } else {
        Err(ApiError::conflict(
            "node.agent_rekey_ineligible",
            "A rekey requires an active, managed Linux Node with a recorded agent verifier.",
        ))
    }
}

/// Issues the node a new nkey; its previous key stops working at its next authorization (within
/// 65 minutes). Also forgets the node's seal key, so its next heartbeat records the key its agent
/// holds now: the way to rotate credentials or recover a lost key on an active managed Linux node.
///
/// Ported from Orbit's `RustNodeAgentRekey::admit`: takes the per-node Operation lock (`409
/// operation.target_busy`) and re-checks running node Operations and managed Linux / checked-in /
/// verifier eligibility (`409 node.agent_rekey_ineligible`) inside the admission transaction.
async fn credentials(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Response> {
    find_node(&node).await?;
    let _claim = claim_node_operation(&state, std::slice::from_ref(&node)).await?;
    let (updated, nats_seed, wire) = super::transaction(async || {
        ensure_no_running_node_operation(&node).await?;
        let current = find_node(&node).await?;
        check_agent_rekey_eligible(&current)?;
        let (nats_key, nats_seed) = nats_auth::issue_node_key();
        db::set_nats_key(&node, &nats_key).await?;
        let updated = find_node(&node).await?;
        let wire = db::node_wire::of(&node).await?;
        Ok((
            updated,
            nats_seed,
            wire.ok_or_else(|| ApiError::not_found("Node not found."))?,
        ))
    })
    .await?;
    // The node's seal key is gone; its next state put records the one its agent holds now.
    state.presence.forget(&node);
    state.node_states.forget(&node);
    // Connections admitted with the old key keep their JWTs until they expire. End them now: the old key no longer
    // passes the auth callout, so only the agent holding the new seed reconnects.
    if let Err(error) = nats_auth::disconnect_node(&state, &wire).await {
        tracing::warn!(%node, %error, "disconnecting the node's NATS connections after a key rotation failed");
    }
    bus_link::changed(&state, "a node's new key").await;
    if let Err(error) = crate::presence::purge_node_state(&state, &wire.ever()).await {
        tracing::warn!(%node, %error, "purging the node's state key after a key rotation failed");
    }
    let tools = db::tools::list(&updated.name).await?;
    let runtimes = converge::runtimes_digest(&updated).await?;
    let conn = db::conn::node_env_summary(&updated.name).await?;
    let fleet_root_ca = db::pki::root_certificate().await?;
    let task_slots_used = db::instances::awake_linux_task_slots(&updated.name).await?;
    Ok(with_credentials(
        StatusCode::OK,
        view(
            &state,
            updated,
            ViewContext {
                tools: &tools,
                runtimes,
                conn: conn.as_ref(),
                detail: false,
                fleet_root_ca: fleet_root_ca.as_deref(),
                approval: &db::provider_approval::load().await?,
                task_slots_used,
                default_resolver: crate::vpn::default_resolver().await?,
                hub_destination: crate::vpn::hub_destination(&state).await?,
                // The node reports nothing until its agent holds the new key.
                rex_url: None,
            },
        ),
        &nats_seed,
    ))
}

fn require_peer_caller(caller: Option<Extension<access::Caller>>) -> ApiResult<access::Caller> {
    caller.map(|Extension(c)| c).ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })
}

/// `data`, what the calling node is told of itself, with the Hub's HTTP origin when it is configured
/// ([`AppState::hub_url`]). Never a guess: a node told none keeps what it has.
fn with_hub_url(state: &AppState, mut data: Value) -> Value {
    if let Some(url) = state.hub_url.as_deref() {
        data["hub_url"] = json!(url);
    }
    data
}

/// Identifies the calling WireGuard peer node and returns its connection parameters.
async fn whoami(state: Inject<AppState>, caller: Option<Extension<access::Caller>>) -> ApiResult {
    let caller = require_peer_caller(caller)?;
    let n = find_node(&caller.node).await?;
    let ip = n.wireguard_ip.clone().unwrap_or_else(|| n.host.clone());
    Ok(data(with_hub_url(
        &state,
        json!({
            "id": n.id.to_string(),
            "node": n.name,
            "ip": ip,
            "platform": n.platform,
            "agent": n.agent,
            "online": state.presence.is_online(&n.name),
            "nats_url": state.broker.agent_url(),
            "subject_prefix": state.subject_prefix.as_ref(),
            "hub_public_key": db::hub_key::public_key().await?,
        }),
    )))
}

/// Linux and macOS peers may self-enroll. iPhone and iPad peers stay operator devices.
fn check_self_enroll_platform(node: &db::Node) -> ApiResult<()> {
    match node.platform.as_str() {
        "linux" | "macos" => Ok(()),
        other => Err(ApiError::validation(
            "platform",
            format!(
                "Self-enrollment is only supported for Linux and macOS nodes; node {} runs {other}.",
                node.name
            ),
        )),
    }
}

/// Refuses a new key for a node whose agent has connected with the key it holds, unless the request asks for
/// re-enrollment by name and its caller has Hub authority.
///
/// Any request from the node's WireGuard address acts as the node. A new key ends the running agent's access and
/// hands the node's NATS identity to whoever asked, so the first enrollment is open to the peer and a repeat is not.
/// A node whose agent never connected holds no working identity yet: it enrolls again freely, which recovers a seed
/// lost during setup.
async fn check_self_enrollment(
    state: &AppState,
    caller: &access::Caller,
    node: &db::Node,
    reenroll: bool,
) -> ApiResult<()> {
    if node.nats_key.is_none() || !node.has_checked_in() {
        return Ok(());
    }
    if !reenroll {
        return Err(ApiError::conflict(
            "node.already_enrolled",
            format!(
                "Node {} is enrolled and its agent has connected. A new key needs reenroll: true from a caller with Hub authority; the current key then stops working.",
                node.name
            ),
        ));
    }
    super::require_access(state, caller, &access::Scope::Hub).await
}

/// Self-enrolls the calling Linux or macOS WireGuard peer as a managed Orbit node, issuing a fresh
/// per-node NATS nkey seed (returned once) and enabling Orbit Agent on the existing record in place.
/// The optional body `{"reenroll": true}` asks for a new key on an enrolled node
/// ([`check_self_enrollment`]). A Mac may send its own account as `primary_user`, which becomes the node's login user
/// only while the node has none. iPhone and iPad peers (`ios` or `ipados`) stay operator devices.
async fn self_enroll(
    state: Inject<AppState>,
    caller: Option<Extension<access::Caller>>,
    body: Bytes,
) -> ApiResult<Response> {
    let caller = require_peer_caller(caller)?;
    let body = object(&body, &["reenroll", "primary_user"])?;
    let reenroll = match body.get("reenroll") {
        None => false,
        Some(Value::Bool(reenroll)) => *reenroll,
        Some(_) => return Err(ApiError::validation("reenroll", "must be true or false")),
    };
    let primary_user = opt_string(&body, "primary_user")?.flatten();
    let node_name = caller.node.clone();
    let _claim = claim_node_operation(&state, std::slice::from_ref(&node_name)).await?;
    let (updated, nats_seed, rotated) = super::transaction(async || {
        ensure_no_running_node_operation(&node_name).await?;
        let current = find_node(&node_name).await?;
        check_self_enroll_platform(&current)?;
        check_self_enrollment(&state, &caller, &current, reenroll).await?;
        let rotated = match current.nats_key {
            Some(_) => db::node_wire::of(&node_name).await?,
            None => None,
        };
        // A Mac that names no usable account still enrolls: `node:update` names one later.
        if current.platform == "macos"
            && let Some(user) = primary_user.as_deref()
            && orbit_proto::is_login_user(user)
        {
            db::node_settings::init_login_user(&node_name, user).await?;
        }
        let (nats_key, nats_seed) = nats_auth::issue_node_key();
        db::enable_node_agent(&node_name, &nats_key).await?;
        let updated = find_node(&node_name).await?;
        Ok((updated, nats_seed, rotated))
    })
    .await?;
    state.presence.forget(&node_name);
    state.node_states.forget(&node_name);
    if let Some(wire) = rotated {
        if let Err(error) = nats_auth::disconnect_node(&state, &wire).await {
            tracing::warn!(
                node = %node_name,
                %error,
                "disconnecting the node's NATS connections after self-enrollment key rotation failed"
            );
        }
        bus_link::changed(&state, "a node that enrolled again").await;
        if let Err(error) = crate::presence::purge_node_state(&state, &wire.ever()).await {
            tracing::warn!(
                node = %node_name,
                %error,
                "purging the node's state key after self-enrollment key rotation failed"
            );
        }
    }
    let ip = updated
        .wireguard_ip
        .clone()
        .unwrap_or_else(|| updated.host.clone());
    Ok(with_credentials(
        StatusCode::OK,
        with_hub_url(
            &state,
            json!({
                "id": updated.id.to_string(),
                "node": updated.name,
                "ip": ip,
                "platform": updated.platform,
                "agent": updated.agent,
                "nats_url": state.broker.agent_url(),
                "subject_prefix": state.subject_prefix.as_ref(),
                "hub_public_key": db::hub_key::public_key().await?,
            }),
        ),
        &nats_seed,
    ))
}

/// Certifies the calling node's key for the message bus and says where the bus is. The node signs the request with its own
/// key ([`orbit_proto::node_key`]), so another program at its address gets nothing.
async fn bus_certificate(
    state: Inject<AppState>,
    caller: Option<Extension<access::Caller>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Result<Json<Certify>, JsonRejection>,
) -> ApiResult<Response> {
    let caller = require_peer_caller(caller)?;
    let refused = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "node.certificate_refused",
            "The request is not one this node signed just now.",
        )
    };
    let unavailable = |why| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "bus.unavailable", why);
    let Extension(ConnectInfo(peer)) = peer.ok_or_else(refused)?;
    let Json(request) = body?;
    if request.node != db::node_ids::require(&caller.node).await?.to_string() {
        return Err(refused());
    }
    let certified = bus_link::certify(&state, &request, peer.ip(), Utc::now())
        .await
        .map_err(|error| match error {
            CertifyError::Refused => refused(),
            CertifyError::KeyInvalid(why) => ApiError::validation("public_key", why),
            CertifyError::NoBus => unavailable("The fleet runs no message bus."),
            CertifyError::Failed(why) => {
                tracing::error!(node = %caller.node, %why, "a node got no certificate for the message bus");
                unavailable("The Hub cannot certify the node now.")
            }
        })?;
    Ok(([(header::CACHE_CONTROL, "no-store")], data(certified)).into_response())
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut nodes = db::list_nodes(after.as_deref(), limit + 1).await?;
    let next = if nodes.len() > limit {
        nodes.truncate(limit);
        nodes.last().map(|n| encode_cursor(&n.name))
    } else {
        None
    };
    let mut views = Vec::with_capacity(nodes.len());
    let access = if access::has_hub_authority(&state, &caller.node).await? {
        None
    } else {
        Some(db::access::grants_of(&caller.node).await?.0)
    };
    let conn_envs: std::collections::HashMap<String, db::conn::NodeEnvironmentSummary> =
        db::conn::list_node_env_summaries()
            .await?
            .into_iter()
            .map(|env| (env.node.clone(), env))
            .collect();
    let fleet_root_ca = db::pki::root_certificate().await?;
    let task_slots_used = db::instances::awake_linux_task_slots_by_node().await?;
    let default_resolver = crate::vpn::default_resolver().await?;
    let hub_destination = crate::vpn::hub_destination(&state).await?;
    let approval = db::provider_approval::load().await?;
    for n in nodes {
        let tools = db::tools::list(&n.name).await?;
        let runtimes = converge::runtimes_digest(&n).await?;
        let detail = access
            .as_ref()
            .is_none_or(|nodes| nodes.binary_search(&n.name).is_ok());
        let conn = if let Some(env) = conn_envs.get(&n.name)
            && access::allows(&caller.node, &n.name).await?
        {
            Some(env)
        } else {
            None
        };
        let used = task_slots_used.get(&n.name).copied().unwrap_or(0);
        let rex_url = rex_url(&state, &caller, &n).await?;
        views.push(view(
            &state,
            n,
            ViewContext {
                tools: &tools,
                runtimes,
                conn,
                detail,
                fleet_root_ca: fleet_root_ca.as_deref(),
                approval: &approval,
                task_slots_used: used,
                default_resolver,
                hub_destination,
                rex_url,
            },
        ));
    }
    Ok(page(views, next))
}

async fn show(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    Path(node): Path<String>,
) -> ApiResult {
    let n = find_node(&node).await?;
    let tools = db::tools::list(&n.name).await?;
    let runtimes = converge::runtimes_digest(&n).await?;
    let (can_access, accessible_by) = db::access::grants_of(&n.name).await?;
    let conn = if let Some(env) = db::conn::node_env_summary(&n.name).await?
        && (access::allows(&caller.node, &n.name).await?
            || access::has_hub_authority(&state, &caller.node).await?)
    {
        Some(env)
    } else {
        None
    };
    let fleet_root_ca = db::pki::root_certificate().await?;
    let task_slots_used = db::instances::awake_linux_task_slots(&n.name).await?;
    let rex_url = rex_url(&state, &caller, &n).await?;
    let mut node = view(
        &state,
        n,
        ViewContext {
            tools: &tools,
            runtimes,
            conn: conn.as_ref(),
            detail: true,
            fleet_root_ca: fleet_root_ca.as_deref(),
            approval: &db::provider_approval::load().await?,
            task_slots_used,
            default_resolver: crate::vpn::default_resolver().await?,
            hub_destination: crate::vpn::hub_destination(&state).await?,
            rex_url,
        },
    );
    node["access"] = json!({"can_access": can_access, "accessible_by": accessible_by});
    Ok(data(node))
}

/// What a node removal asks for, as Orbit's `RemoveNodeRequest` reads its optional body: `offline` removes the
/// records without contacting the node, and `force` consents to the removal's blast radius. Only those keys, each a
/// JSON boolean; `offline` needs `force`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Removal {
    offline: bool,
    force: bool,
}

fn removal(body: &[u8]) -> Result<Removal, ApiError> {
    let flags = bool_flags(body, &["force", "offline"])?;
    let removal = Removal {
        force: flags[0],
        offline: flags[1],
    };
    if removal.offline && !removal.force {
        return Err(ApiError::validation(
            "force",
            "The force field must be true when offline removal is requested.",
        ));
    }
    Ok(removal)
}

/// Deletes an admitted Operation (and any idempotency receipt) and releases its lock when
/// synchronous pre-dispatch revocation fails before the job starts.
async fn abort_unstarted_operation(state: &AppState, op_id: uuid::Uuid) {
    let _ = db::transaction(async |_| {
        db::sql("DELETE FROM operation_idempotency_keys WHERE operation_id = ?1")?
            .bind(op_id.to_string())
            .delete()
            .await?;
        db::sql("DELETE FROM operations WHERE id = ?1")?
            .bind(op_id.to_string())
            .delete()
            .await?;
        Ok(())
    })
    .await;
    state.locks.release(op_id);
}

async fn validate_removal_target(
    state: &AppState,
    node: &str,
    offline: bool,
    force: bool,
) -> ApiResult<()> {
    let n = find_node(node).await?;
    if !n.roles.is_empty() && !force {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.confirmation_required",
            "Offline or role-shedding removal requires explicit force confirmation.",
        ));
    }
    if let Some(refused) = db::node_removal::refusal_for(node, offline).await? {
        return Err(ApiError::conflict(refused.code, refused.message));
    }
    if !offline && (!n.agent || n.platform != "linux") {
        return Err(ApiError::conflict(
            "node.executor_unavailable",
            "This Node runs no agent that can remove Orbit from it. Remove it with offline and force.",
        ));
    }
    if !offline {
        super::require_online_at_request(state, &n, || {
            ApiError::conflict(
                "node.unreachable",
                "The Node does not answer. Remove it with offline and force.",
            )
        })?;
    }
    Ok(())
}

/// Claims removal, removes the node's grants, and revokes its identity once the `node.remove`
/// Operation owns exclusive Hub FIFO access to `name`. Releases the removal claim on revocation
/// failure so the node stays usable and retries cleanly.
async fn prepare_removal(
    state: &AppState,
    name: &str,
    offline: bool,
    force: bool,
) -> ApiResult<()> {
    let _access_claim = state.locks.claim_revoking([name]).await?;
    super::transaction(async || {
        validate_removal_target(state, name, offline, force).await?;
        if let Some(refused) = db::node_removal::claim(name, offline, Utc::now()).await? {
            return Err(ApiError::conflict(refused.code, refused.message));
        }
        db::access::remove_node_grants(name).await?;
        Ok(())
    })
    .await?;
    // The grants are gone, also when the revocation below fails: every node that admitted this one gets its new order.
    state.reconcile_terminals(None);
    if let Err(error) =
        access::revoke_identity(state, name, access::Revocation::Removal { offline }).await
    {
        if let Err(release) = db::node_removal::release(name).await {
            tracing::warn!(%name, %release, "releasing the node removal claim failed");
        }
        return Err(error);
    }
    Ok(())
}

/// Orbit's node removal admission: consent, then the records the node still owns, then whether its agent can be
/// reached. A node with roles needs `force`, since its removal sheds them; a node that does not answer needs
/// `offline` and `force`. Admits the Operation first so no concurrent claim can race between revocation and
/// Operation insertion, then revokes grants and identity once exclusive ownership is held.
async fn remove(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    if state.serving_node.as_deref() == Some(&node) {
        return Err(ApiError::conflict(
            "node.serving_host",
            "The Hub's serving host cannot be removed.",
        ));
    }
    let Removal { offline, force } = removal(&body)?;
    find_node(&node).await?;
    ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
    let op = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
        ensure_no_running_node_operation(&node).await?;
        validate_removal_target(&state, &node, offline, force).await?;
        Ok(operations::record(
            &node,
            kind::NODE_REMOVE,
            json!({"offline": offline, "force": force}),
        )
        .await?)
    })
    .await?;
    let name = node.clone();
    if op.status == db::Status::Running {
        // Exclusive ownership is already held by `op.id` (no claim handoff gap): revoke now so a
        // revocation failure answers synchronously without leaving an orphaned Operation or lock.
        if let Err(error) = prepare_removal(&state, &node, offline, force).await {
            abort_unstarted_operation(&state, op.id).await;
            return Err(error);
        }
        operations::run(&state, op.clone(), move |s| async move {
            operations::node_remove(s, name, offline).await
        });
    } else {
        operations::run(&state, op.clone(), move |s| async move {
            prepare_removal(&s, &name, offline, force)
                .await
                .map_err(|e| operations::JobError::coded(e.code, e.message))?;
            operations::node_remove(s, name, offline).await
        });
    }
    Ok(accepted(op))
}

/// Without its agent nothing could turn the node's Terminal off or end a peer's access to it.
fn refuse_serving_terminal(node: &db::Node) -> ApiResult<()> {
    if node.settings.serves_terminal() {
        return Err(ApiError::conflict(
            "node.terminal_enabled",
            format!(
                "Node {} serves Remote Control Terminal: turn remote_control_terminal off first.",
                node.name
            ),
        ));
    }
    Ok(())
}

/// Removes Orbit Agent from the Hub's serving host while it is reachable and returns its record
/// to agentless, keeping its WireGuard address, public key, roles, and access grants intact.
async fn remove_agent(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Response> {
    let n = find_node(&node).await?;
    if !state.is_serving_node(&node) {
        return Err(ApiError::conflict(
            "node.not_serving_host",
            "Only the Hub's serving host can return to agentless; use node:remove for other Nodes.",
        ));
    }
    if !n.agent || n.platform != "linux" {
        return Err(ApiError::conflict(
            "node.executor_unavailable",
            "This Node runs no agent to remove.",
        ));
    }
    refuse_serving_terminal(&n)?;
    super::require_online_at_request(&state, &n, || {
        ApiError::conflict("node.unreachable", "The Node does not answer.")
    })?;
    ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
    let op = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
        ensure_no_running_node_operation(&node).await?;
        let current = find_node(&node).await?;
        if !current.agent || current.platform != "linux" {
            return Err(ApiError::conflict(
                "node.executor_unavailable",
                "This Node runs no agent to remove.",
            ));
        }
        refuse_serving_terminal(&current)?;
        super::require_online_at_request(&state, &current, || {
            ApiError::conflict("node.unreachable", "The Node does not answer.")
        })?;
        Ok(operations::record(&node, kind::NODE_AGENT_REMOVE, json!({})).await?)
    })
    .await?;
    let name = node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        operations::node_agent_remove(s, name).await
    });
    Ok(accepted(op))
}

async fn role_list(Path(node): Path<String>) -> ApiResult {
    Ok(data(find_node(&node).await?.roles))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleBody {
    role: String,
    #[serde(default)]
    settings: Option<Value>,
}

async fn role_add(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Result<Json<RoleBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    check_role(&body.role)?;
    let n = find_node(&node).await?;
    let role = body.role;
    check_role_mutable(&role)?;
    // The switch has conditions of its own, which node:update checks.
    if body
        .settings
        .as_ref()
        .is_some_and(|settings| settings.get(TERMINAL_SWITCH).is_some())
    {
        return Err(ApiError::validation(
            TERMINAL_SWITCH,
            "Set remote_control_terminal with node:update.",
        ));
    }
    check_managed_node_eligible(&n, "Role work requires its exact managed Node worker.")?;
    check_role_add_singleton(&node, &role).await?;
    check_role_add_conflict(&role, &n.roles)?;
    let merged_settings = match &body.settings {
        Some(patch) => Some(super::node_settings::apply_settings_patch(
            &n,
            &n.platform,
            patch,
        )?),
        None => None,
    };
    if n.roles
        .iter()
        .any(|r| r.role == role && r.status == "active")
    {
        return Err(ApiError::conflict(
            "role.exists",
            format!("node {node} already has role {role}"),
        ));
    }
    ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
    // Re-check under the transaction so concurrent node Operations, platform edits,
    // or cross-node singleton claims cannot race past admission.
    let settings_patch = body.settings.clone();
    let op = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
        ensure_no_running_node_operation(&node).await?;
        let current_node = find_node(&node).await?;
        check_managed_node_eligible(
            &current_node,
            "Role work requires its exact managed Node worker.",
        )?;
        check_role_add_singleton(&node, &role).await?;
        check_role_add_state(&node, &role, &current_node.roles)?;
        let op = operations::record(&node, kind::ROLE_ADD, json!({"role": role})).await?;
        if op.status == db::Status::Running {
            if let Some(patch) = &body.settings {
                let next = super::node_settings::apply_settings_patch(
                    &current_node,
                    &current_node.platform,
                    patch,
                )?;
                db::node_settings::set_settings(&node, &next).await?;
                if super::node_settings::linux_task_settings_changed(&current_node.settings, &next)
                {
                    crate::extensions::linux_task_capacity_changed().await?;
                }
            } else if let Some(next) = &merged_settings {
                db::node_settings::set_settings(&node, next).await?;
                if super::node_settings::linux_task_settings_changed(&current_node.settings, next) {
                    crate::extensions::linux_task_capacity_changed().await?;
                }
            }
            db::set_role(&node, &role, "pending", Utc::now()).await?;
        }
        Ok(op)
    })
    .await?;
    let deferred = op.status == db::Status::Queued;
    if !deferred && merged_settings.is_some() {
        state.node_states.forget(&node);
    }
    let (n2, r2) = (node.clone(), role.clone());
    operations::run(&state, op.clone(), move |s| async move {
        if deferred {
            let forgot_settings = super::transaction(async || {
                let current_node = find_node(&n2).await?;
                check_managed_node_eligible(
                    &current_node,
                    "Role work requires its exact managed Node worker.",
                )?;
                check_role_add_singleton(&n2, &r2).await?;
                check_role_add_state(&n2, &r2, &current_node.roles)?;
                let mut forgot = false;
                if let Some(patch) = &settings_patch {
                    let next = super::node_settings::apply_settings_patch(
                        &current_node,
                        &current_node.platform,
                        patch,
                    )?;
                    db::node_settings::set_settings(&n2, &next).await?;
                    if super::node_settings::linux_task_settings_changed(
                        &current_node.settings,
                        &next,
                    ) {
                        crate::extensions::linux_task_capacity_changed().await?;
                    }
                    forgot = true;
                }
                db::set_role(&n2, &r2, "pending", Utc::now()).await?;
                Ok(forgot)
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?;
            if forgot_settings {
                s.node_states.forget(&n2);
            }
        }
        operations::role_add(s, n2, r2).await
    });
    Ok(accepted(op))
}

/// The optional body of a role removal, as Orbit's `RemoveNodeRoleRequest` reads it: `force`
/// consents to removing the role (required for every role removal), and `purge_data` also deletes
/// the data the role keeps (the database role's volume and password) and needs `force: true`.
/// Only those keys, each a JSON boolean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoleRemoval {
    force: bool,
    purge_data: bool,
}

fn role_removal(body: &[u8]) -> Result<RoleRemoval, ApiError> {
    let [force, purge_data] = bool_flags(body, &["force", "purge_data"])?[..] else {
        unreachable!("two keys give two flags");
    };
    if purge_data && !force {
        return Err(ApiError::validation(
            "force",
            "The force field must be true when purge data is requested.",
        ));
    }
    Ok(RoleRemoval { force, purge_data })
}

/// An optional JSON object body of boolean flags: each of `keys`, false when absent. Any other key is refused.
fn bool_flags(body: &[u8], keys: &[&str]) -> Result<Vec<bool>, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(vec![false; keys.len()]);
    }
    let v: Value =
        serde_json::from_slice(body).map_err(|e| ApiError::validation("body", e.to_string()))?;
    let Value::Object(v) = v else {
        return Err(ApiError::validation("body", "must be a JSON object"));
    };
    if v.keys().any(|k| !keys.contains(&k.as_str())) {
        return Err(ApiError::validation(
            "body",
            format!("only {} are supported", keys.join(" and ")),
        ));
    }
    keys.iter()
        .map(|key| match v.get(*key) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(ApiError::validation(key, "must be true or false")),
        })
        .collect()
}

async fn role_remove(
    state: Inject<AppState>,
    Path((node, role)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let RoleRemoval {
        force,
        purge_data: purge,
    } = role_removal(&body)?;
    let n = find_node(&node).await?;
    check_role(&role)?;
    check_role_mutable(&role)?;
    if !force {
        return Err(ApiError::validation_with_details(
            "Use --force to remove this node role.",
            json!({
                "field": "force",
                "reason": "destructive_consent_required",
                "role": role,
            }),
        ));
    }
    check_managed_node_eligible(&n, "Role removal requires a managed Linux Node.")?;
    let role = recorded_role(&n, role);
    let absent = |node: &str, role: &str| {
        ApiError::not_found(format!("node {node} has no role {}", ownership_name(role)))
    };
    let current = db::get_role(&node, &role)
        .await?
        .ok_or_else(|| absent(&node, &role))?;
    if matches!(current.status.as_str(), "pending" | "removing") {
        return Err(claim_busy(&role, &current.status, true));
    }
    if let Some(refused) = db::node_removal::role_refusal(&node, &role).await? {
        return Err(ApiError::conflict(refused.code, refused.message));
    }
    ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
    let (op, previous) = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
        ensure_no_running_node_operation(&node).await?;
        let current_node = find_node(&node).await?;
        check_managed_node_eligible(&current_node, "Role removal requires a managed Linux Node.")?;
        let current = current_node
            .roles
            .into_iter()
            .find(|r| r.role == role)
            .ok_or_else(|| absent(&node, &role))?;
        if matches!(current.status.as_str(), "pending" | "removing") {
            return Err(claim_busy(&role, &current.status, true));
        }
        if let Some(refused) = db::node_removal::role_refusal(&node, &role).await? {
            return Err(ApiError::conflict(refused.code, refused.message));
        }
        let op = operations::record(
            &node,
            kind::ROLE_REMOVE,
            json!({"role": role, "purge_data": purge, "previous": current.status}),
        )
        .await?;
        if op.status == db::Status::Running {
            db::set_role(&node, &role, "removing", Utc::now()).await?;
        }
        Ok((op, current.status))
    })
    .await?;
    let deferred = op.status == db::Status::Queued;
    let (n2, r2) = (node.clone(), role.clone());
    operations::run(&state, op.clone(), move |s| async move {
        let previous = if deferred {
            super::transaction(async || {
                let current_node = find_node(&n2).await?;
                check_managed_node_eligible(
                    &current_node,
                    "Role removal requires a managed Linux Node.",
                )?;
                let current = current_node
                    .roles
                    .into_iter()
                    .find(|r| r.role == r2)
                    .ok_or_else(|| absent(&n2, &r2))?;
                if matches!(current.status.as_str(), "pending" | "removing") {
                    return Err(claim_busy(&r2, &current.status, true));
                }
                if let Some(refused) = db::node_removal::role_refusal(&n2, &r2).await? {
                    return Err(ApiError::conflict(refused.code, refused.message));
                }
                db::set_role(&n2, &r2, "removing", Utc::now()).await?;
                Ok(current.status)
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?
        } else {
            previous
        };
        operations::role_remove(s, n2, r2, purge, previous).await
    });
    Ok(accepted(op))
}

/// The body of a pool expansion. The API refuses a field it does not know; the action's params
/// ([`orbit_proto::storage::PoolExpandRequest`]) ignore one, so Hub and agent versions can differ.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolExpandBody {
    #[serde(default)]
    pool: Option<String>,
    size: u64,
}

async fn pool_expand(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Result<Json<PoolExpandBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(PoolExpandBody { pool, size }) = body?;
    let body = orbit_proto::storage::PoolExpandRequest { pool, size };
    if let Err(err) = body.validate() {
        return Err(ApiError::validation(err.field, err.message));
    }
    let pool = body
        .pool
        .unwrap_or_else(|| format!("{}-releases", state.name_prefix));
    let size = body.size;
    let n = find_node(&node).await?;
    check_managed_node_eligible(&n, "Pool expansion requires a managed Linux Node.")?;
    ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
    let op = super::transaction(async || {
        ensure_no_node_claim(&state, std::slice::from_ref(&node)).await?;
        if db::has_open_node_lifecycle_operation(&node).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
        let current = find_node(&node).await?;
        check_managed_node_eligible(&current, "Pool expansion requires a managed Linux Node.")?;
        Ok(operations::record(
            &node,
            kind::NODE_POOL_EXPAND,
            json!({"pool": pool, "size": size}),
        )
        .await?)
    })
    .await?;
    let (n2, p2) = (node.clone(), pool.clone());
    operations::run(&state, op.clone(), move |s| async move {
        operations::node_pool_expand(s, n2, p2, size).await
    });
    Ok(accepted(op))
}

/// Holds every node in `nodes` for a non-Operation node claim (settings rename, credentials,
/// cluster membership), matching Orbit's per-node `OperationStore::lockKey('node', id)`
/// (`409 operation.target_busy`).
pub async fn claim_node_operation(
    state: &AppState,
    nodes: &[String],
) -> ApiResult<crate::locks::Claim> {
    let mut ids = Vec::with_capacity(nodes.len());
    for node in nodes {
        ids.push(find_node(node).await?.id);
    }
    state.locks.try_claim_nodes(ids).map_err(|_| {
        ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        )
    })
}

/// Refuses an admission when a synchronous in-memory [`Claim`] (such as PKI, cluster mutation, or
/// node rename) currently holds any node in `nodes` (`409 operation.target_busy`).
pub async fn ensure_no_node_claim(state: &AppState, nodes: &[String]) -> ApiResult<()> {
    for node in nodes {
        // A node that is not there yet, as `node:add` checks, is claimed by nothing.
        if let Some(id) = db::node_ids::find(node).await?
            && state.locks.has_node_claim(id)
        {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
    }
    Ok(())
}

/// Refuses a node Operation when SQLite already records a running node lifecycle, role, or
/// converge Operation on `node`, matching Orbit's per-node `lock_key`
/// (`409 operation.target_busy`).
pub async fn ensure_no_running_node_operation(node: &str) -> ApiResult<()> {
    if db::has_running_node_operation(node).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct ActionBody {
    kind: String,
    #[serde(default)]
    params: Value,
}

/// The action kinds the debug route sends. Each has no endpoint of its own, so the Hub's records stay right, and
/// neither its params nor its answer hold a secret, which the Operation would store. Every other kind is refused.
pub(super) const DEBUG_ACTIONS: &[&str] = &[
    action::PING,
    action::INSTANCE_SLEEP,
    action::INSTANCE_WAKE,
    action::SCHEDULE_ENABLE,
    action::SCHEDULE_DISABLE,
    action::SCHEDULE_RUN,
    action::TOOL_MANAGER_LIST,
];

/// Debugging: sends the agent one of [`DEBUG_ACTIONS`] as Operation `node.action`. The params are stored as the
/// Operation input, so params the shared redactor would change (a password, token or key) are refused too.
async fn run_action(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Result<Json<ActionBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if !DEBUG_ACTIONS.contains(&body.kind.as_str()) {
        return Err(ApiError::validation(
            "kind",
            format!(
                "{} is not a debug action; debug actions are {}",
                body.kind,
                DEBUG_ACTIONS.join(", ")
            ),
        ));
    }
    let input = json!({"kind": body.kind, "params": body.params});
    if crate::redact::sanitize(&body.params) != body.params {
        return Err(ApiError::validation(
            "params",
            "must not hold a secret, which the Operation would store",
        ));
    }
    find_node(&node).await?;
    if body.kind == action::INSTANCE_WAKE
        && let Some(id) = body.params["instance_id"].as_i64()
    {
        operations::power::guard_external_wake(id).await?;
    }
    let n2 = node.clone();
    let op = operations::start(&state, &node, kind::ACTION, input, move |s| {
        operations::node_action(s, n2, body.kind, body.params)
    })
    .await?;
    Ok(accepted(op))
}

pub use orbit_hub_core::api::{check_managed_node_eligible, find_node};

#[cfg(test)]
#[path = "dns_health_tests.rs"]
mod dns_health_tests;

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use orbit_hub_test_support::{
        FP, assert_operations_hold_none_of, call, finished, online_node, state,
    };
    use orbit_proto::{ActionError, action};
    use serde_json::{Value, json};

    use crate::bus::{Bus, fake::Agent};

    #[test]
    fn enrollment_accepts_the_linux_architecture_and_rejects_misspelled_settings() {
        let mut body =
            json!({"name":"web", "settings":{"linux_architecture":"aarch64","task_slots":2}});
        let request: super::AddBody = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(
            request.settings.linux_arch(),
            orbit_proto::role_settings::LinuxArchitecture::Aarch64
        );
        body["settings"]["linux_arch"] = json!("aarch64");
        assert!(serde_json::from_value::<super::AddBody>(body).is_err());
    }

    #[test]
    fn vpn_and_dns_are_enrolled_together() {
        for (requested, enrolled) in [
            (&["vpn"][..], &["vpn", "dns"][..]),
            (&["dns"], &["dns", "vpn"]),
            (&["app-dev", "vpn"], &["app-dev", "vpn", "dns"]),
            (&["dns", "vpn"], &["dns", "vpn"]),
            (&["app-dev"], &["app-dev"]),
        ] {
            let mut roles: Vec<String> = requested.iter().map(|&r| r.to_owned()).collect();
            super::co_locate_dns(&mut roles);
            assert_eq!(roles, enrolled, "{requested:?}");
        }
    }

    /// Nothing else sends a node's model requests, so nothing but a live report counts.
    #[laravel::test(app = crate::app::testing)]
    async fn a_node_shows_whether_it_reaches_the_ai_router_itself(app: Application) {
        let state = state(&app).await;
        let now = chrono::Utc::now();
        crate::db::insert_node("dev", "10.0.0.5", &[], now)
            .await
            .unwrap();
        assert!(
            crate::presence::test_seen("dev", "0.1.0", now)
                .await
                .unwrap()
        );
        let shown = async || {
            let (status, node) = call(&state, Method::GET, "/api/v1/nodes/dev", None).await;
            assert_eq!(status, StatusCode::OK, "{node}");
            let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
            let listed = list["data"].as_array().unwrap();
            let listed = listed.iter().find(|n| n["name"] == "dev").unwrap();
            let ready = &node["data"]["ai_router_direct_ready"];
            assert_eq!(&listed["ai_router_direct_ready"], ready);
            ready.as_bool().unwrap()
        };
        assert!(!shown().await, "an agent that uses the relay");
        let mut beat = crate::presence::test_beat("dev");
        beat.ai_router_direct_ready = true;
        state.presence.test_put(beat.clone(), now);
        assert!(shown().await);
        state
            .presence
            .test_put(beat, now - chrono::TimeDelta::minutes(5));
        assert!(!shown().await, "an offline node proves nothing");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn debug_action_refuses_kinds_with_own_endpoint_and_secrets(app: Application) {
        let state = state(&app).await;
        call(
            &state,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"name": "n", "host": "h", "wireguard_ip": "10.44.0.40", "ssh_host_fingerprint": FP})),
        )
        .await;
        let secret = "debug-secret-value-0123456789";
        for kind in [
            "node.remove",
            "role.add",
            "node.converge",
            "instance.create",
            "instance.connection_environment",
            "database.create",
            "process.create",
            "process.logs",
            "websocket.listener",
            "no.such_action",
        ] {
            let (status, _) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/n/actions",
                Some(json!({"kind": kind, "params": {"environment": {"set": [{"key": "APP_KEY", "value": secret}]}}})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
        }
        for params in [
            json!({"password": secret}),
            json!({"auth": format!("Bearer {secret}")}),
            json!({"url": format!("https://user:{secret}@example.test")}),
        ] {
            let (status, _) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/n/actions",
                Some(json!({"kind": "ping", "params": params})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{params}");
        }
        // Every accepted kind refuses params with a secret and stores the params of its documented shape.
        for kind in super::DEBUG_ACTIONS {
            let params = json!({"instance_id": 1, "instance_ids": [1], "schedule_id": 1, "import": "i",
                "domains": ["a.test"], "probes": [], "id": "r", "port": 22, "protocol": "tcp", "source": "any"});
            let mut leaking = params.clone();
            leaking["secret"] = json!(secret);
            let (status, _) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/n/actions",
                Some(json!({"kind": kind, "params": leaking})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
            let (status, body) = call(
                &state,
                Method::POST,
                "/api/v1/nodes/n/actions",
                Some(json!({"kind": kind, "params": params})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{kind}");
            assert_eq!(
                body["data"]["input"],
                json!({"kind": kind, "params": params})
            );
        }
        assert_operations_hold_none_of(&[secret]).await;
    }

    fn debugged_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = Agent::new(|kind, params| match kind {
                action::SCHEDULE_RUN => {
                    Ok(json!({"schedule_id": params["schedule_id"], "exit_code": 0}))
                }
                _ => Err(ActionError::coded("tool.manager_failed", "apt is locked")),
            });
            state.bus = std::sync::Arc::new(
                Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    /// The debug action ends with what the agent answered: its output as the result, or its error and code.
    #[laravel::test(app = debugged_agent)]
    async fn debug_action_ends_with_the_agents_answer(app: Application) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap().clone();
        online_node(&agent, "n", &["app-dev"]).await;
        let run = async |body: Value| {
            let (status, res) =
                call(&state, Method::POST, "/api/v1/nodes/n/actions", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            assert_eq!(res["data"]["kind"], "node.action");
            finished(&state, res["data"]["id"].as_str().unwrap()).await
        };
        let done = run(json!({"kind": "schedule.run", "params": {"schedule_id": 7}})).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"], json!({"schedule_id": 7, "exit_code": 0}));

        let failed = run(json!({"kind": "tool.manager_list", "params": {}})).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert_eq!(failed["error_code"], "tool.manager_failed", "{failed}");
        assert!(failed["error"].as_str().unwrap().contains("apt is locked"));

        let sent: Vec<_> = agent
            .runs()
            .into_iter()
            .map(|run| (run.node, run.kind, run.params))
            .collect();
        assert_eq!(
            sent,
            [
                ("n".into(), "schedule.run".into(), json!({"schedule_id": 7})),
                ("n".into(), "tool.manager_list".into(), json!({})),
            ]
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_views_tell_a_pinned_hub_key_from_an_unpinned_and_an_unable_agent(
        app: Application,
    ) {
        use orbit_hub_test_support::HubRequests as _;

        let state = laravel::container::resolve::<crate::AppState>()
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let key = "A".repeat(43);
        let pins = [orbit_proto::HUB_KEY_PIN_CAPABILITY];
        for (name, capabilities, pinned) in [
            ("old", &[][..], None),
            ("unpinned", &pins[..], None),
            ("pinned", &pins[..], Some(key)),
        ] {
            crate::db::insert_node(name, "10.0.0.1", &[], now)
                .await
                .unwrap();
            let mut beat = crate::presence::test_beat(name);
            beat.hub_public_key.clone_from(&pinned);
            state.presence.test_put(beat, now);
            state.node_states.record_known_roles(
                name,
                orbit_proto::state::KnownRoles {
                    capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
                    ..Default::default()
                },
            );
            let shown = app.get(format!("/api/v1/nodes/{name}")).await;
            shown.assert_ok();
            let shown: serde_json::Value = shown.json();
            let listed: serde_json::Value = app.get("/api/v1/nodes").await.json();
            let listed = listed["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["name"] == name)
                .unwrap();
            for view in [&shown["data"], listed] {
                assert_eq!(view["capabilities"], json!(capabilities), "{view}");
                assert_eq!(view["hub_public_key"], json!(pinned), "{view}");
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn whoami_and_self_enroll_work_for_linux_and_macos_peers(app: Application) {
        use orbit_hub_test_support::HubRequests as _;
        use std::net::Ipv4Addr;

        let mac_ip = Ipv4Addr::new(10, 44, 0, 42);
        let linux_ip = Ipv4Addr::new(10, 44, 0, 43);
        let phone_ip = Ipv4Addr::new(10, 44, 0, 44);
        crate::db::access::insert_operator_node(
            "mac-op",
            &mac_ip.to_string(),
            "macos",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        crate::db::access::insert_operator_node(
            "linux-op",
            &linux_ip.to_string(),
            "linux",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        crate::db::access::insert_operator_node(
            "tablet-1",
            &phone_ip.to_string(),
            "ipados",
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        // Unknown IP gets 403 peer.identity_unknown.
        app.get("/api/v1/nodes/whoami")
            .with_ip(Ipv4Addr::new(10, 44, 0, 99))
            .await
            .assert_status(StatusCode::FORBIDDEN);

        // Registered macOS peer gets its node identity + NATS coordinates.
        let who = app.get("/api/v1/nodes/whoami").with_ip(mac_ip).await;
        who.assert_ok();
        let who_json: serde_json::Value = who.json();
        assert_eq!(who_json["data"]["node"], "mac-op");
        let mac = crate::db::node_ids::require("mac-op").await.unwrap();
        assert_eq!(who_json["data"]["id"], mac.to_string());
        assert_eq!(who_json["data"]["ip"], "10.44.0.42");
        assert_eq!(who_json["data"]["platform"], "macos");
        assert_eq!(who_json["data"]["agent"], false);
        let hub_key = crate::db::hub_key::public_key().await.unwrap();
        assert_eq!(who_json["data"]["hub_public_key"], hub_key);
        // An env-only Hub tells peers the agent URL it always did.
        assert_eq!(who_json["data"]["nats_url"], "nats://127.0.0.1:4222");

        // iPhone/iPad peers stay operator devices.
        let refused = app
            .post("/api/v1/nodes/whoami/enroll")
            .with_ip(phone_ip)
            .await;
        refused.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let refused: serde_json::Value = refused.json();
        assert_eq!(refused["error"]["code"], "validation.failed");
        assert!(
            crate::db::get_node("tablet-1")
                .await
                .unwrap()
                .unwrap()
                .nats_key
                .is_none()
        );

        // Linux and macOS peers self-enroll, receive a one-time NATS user seed, and flip agent=true.
        for (name, ip) in [("linux-op", linux_ip), ("mac-op", mac_ip)] {
            let enrolled = app.post("/api/v1/nodes/whoami/enroll").with_ip(ip).await;
            enrolled.assert_ok();
            let enrolled_json: serde_json::Value = enrolled.json();
            assert_eq!(enrolled_json["data"]["node"], name);
            let id = crate::db::node_ids::require(name)
                .await
                .unwrap()
                .to_string();
            assert_eq!(enrolled_json["data"]["id"], id);
            assert_eq!(crate::db::node_wire::token(name).await.unwrap(), Some(id));
            assert_eq!(enrolled_json["data"]["agent"], true);
            assert_eq!(enrolled_json["data"]["nats_url"], "nats://127.0.0.1:4222");
            assert_eq!(enrolled_json["data"]["hub_public_key"], hub_key);
            let seed = enrolled_json["credentials"]["nats_seed"].as_str().unwrap();
            assert!(seed.starts_with("SU"), "{name}");
            let stored = crate::db::get_node(name).await.unwrap().unwrap();
            assert!(stored.agent, "{name}");
            assert!(stored.nats_key.is_some(), "{name}");
            assert_eq!(stored.login_user, None, "{name}");
        }

        // A Mac names its login user once. Root, an unusable name and a Linux peer's leave it unset.
        let login_user = async |ip: Ipv4Addr, body: serde_json::Value| {
            let who: serde_json::Value = app.get("/api/v1/nodes/whoami").with_ip(ip).await.json();
            let enrolled = app
                .post("/api/v1/nodes/whoami/enroll")
                .with_ip(ip)
                .json(body)
                .await;
            enrolled.assert_ok();
            let name = who["data"]["node"].as_str().unwrap();
            let stored = crate::db::get_node(name).await.unwrap().unwrap();
            stored.login_user
        };
        for body in [
            json!({"primary_user": "root"}),
            json!({"primary_user": "Nick Smith"}),
            json!({"primary_user": "nick;id"}),
            json!({"primary_user": ""}),
            json!({"primary_user": null}),
            json!({"reenroll": false}),
        ] {
            assert_eq!(login_user(mac_ip, body.clone()).await, None, "{body}");
        }
        let nick = json!({"primary_user": "nick"});
        assert_eq!(login_user(linux_ip, nick.clone()).await, None);
        for body in [
            nick,
            json!({}),
            json!({"primary_user": "other"}),
            json!({"primary_user": "root"}),
        ] {
            let stored = login_user(mac_ip, body.clone()).await;
            assert_eq!(stored.as_deref(), Some("nick"), "{body}");
        }
        for body in [json!({"primary_user": 5}), json!({"login_user": "other"})] {
            app.post("/api/v1/nodes/whoami/enroll")
                .with_ip(mac_ip)
                .json(body)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    /// Only the node at its own address, with the key the Hub has for it now, gets a certificate, and the Hub signs the
    /// answer for it.
    #[laravel::test(app = crate::app::testing)]
    async fn a_node_is_certified_at_its_own_address_with_its_own_key(app: Application) {
        use orbit_hub_test_support::HubRequests as _;
        use orbit_proto::node_key::{Certified, Certify, NodeKey};

        const TLS_KEY: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEASJytGEMvX0FpQ4KB4dGON1fcpbncHlQ2+cDStE1ILNU=\n-----END PUBLIC KEY-----\n";
        let (key, stranger) = (NodeKey::generate().unwrap(), NodeKey::generate().unwrap());
        for (name, address, own) in [
            ("beast", "10.44.0.5", &key),
            ("other", "10.44.0.6", &stranger),
        ] {
            let now = chrono::Utc::now();
            crate::db::insert_node(name, address, &[], now)
                .await
                .unwrap();
            crate::db::access::set_address(name, Some(address))
                .await
                .unwrap();
            crate::db::set_nats_key(name, &own.public()).await.unwrap();
        }
        let ask = async |request: &Certify, peer: u8| {
            let request = serde_json::to_value(request).unwrap();
            let asked = app
                .post("/api/v1/nodes/bus-certificate")
                .with_ip([10, 44, 0, peer])
                .json(request);
            let answer = asked.await;
            let kept = answer.headers().get("cache-control").cloned();
            (answer.status().as_u16(), answer.json(), kept)
        };
        let now = chrono::Utc::now().timestamp();
        let id = async |name: &str| {
            crate::db::node_ids::require(name)
                .await
                .unwrap()
                .to_string()
        };
        let (beast, other) = (&*id("beast").await, &*id("other").await);
        let nobody = &*orbit_hub_core::node_id::NodeId::new().to_string();
        let own = Certify::sign(&key, beast, TLS_KEY, now);

        let (status, body, _) = ask(&own, 5).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (503, Some("bus.unavailable"))
        );
        assert_eq!(
            crate::db::bus_access::certified_at("beast").await.unwrap(),
            None
        );
        crate::db::set_role("other", "bus", "active", chrono::Utc::now())
            .await
            .unwrap();

        let changed = |change: fn(&mut Certify)| {
            let mut other = own.clone();
            change(&mut other);
            other
        };
        let refused = [
            ("another node's address", own.clone(), 6),
            (
                "another node's identity",
                Certify::sign(&key, other, TLS_KEY, now),
                5,
            ),
            (
                "another node's identity and address",
                Certify::sign(&key, other, TLS_KEY, now),
                6,
            ),
            (
                "another key",
                Certify::sign(&stranger, beast, TLS_KEY, now),
                5,
            ),
            (
                "an old request",
                Certify::sign(&key, beast, TLS_KEY, now - 3600),
                5,
            ),
            (
                "an unknown node",
                Certify::sign(&key, nobody, TLS_KEY, now),
                5,
            ),
            // The bus knows no names, also of a node that still has one on NATS.
            ("its name", Certify::sign(&key, "beast", TLS_KEY, now), 5),
            ("another TLS key", changed(|r| r.public_key.push('\n')), 5),
            ("another time", changed(|r| r.issued_at += 1), 5),
            ("no signature", changed(|r| r.signature.clear()), 5),
        ];
        for (what, request, peer) in refused {
            let (status, body, _) = ask(&request, peer).await;
            assert_eq!(status, 403, "{what}: {body}");
            assert_eq!(body["error"]["code"], "node.certificate_refused", "{what}");
        }
        let (status, body, _) = ask(&own, 99).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (403, Some("peer.identity_unknown"))
        );
        let garbled = Certify::sign(&key, beast, "no key", now);
        let (status, body, _) = ask(&garbled, 5).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (422, Some("validation.failed"))
        );

        let (status, body, kept) = ask(&own, 5).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(kept.unwrap(), "no-store");
        let hub = crate::db::hub_key::public_key().await.unwrap();
        let hub = orbit_proto::bulk::parse_hub_key(&hub).unwrap();
        let certified: Certified = serde_json::from_value(body["data"].clone()).unwrap();
        assert!(certified.verify(&hub, &own, now));
        assert!(!certified.verify(&hub, &Certify::sign(&key, other, TLS_KEY, now), now));
        assert_eq!(certified.endpoints, ["quic://10.44.0.6:4470"]);
        assert!(
            crate::db::bus_access::certified_at("beast")
                .await
                .unwrap()
                .is_some()
        );
        // The former key, a revoked one and a removed node.
        crate::db::set_nats_key("beast", &NodeKey::generate().unwrap().public())
            .await
            .unwrap();
        assert_eq!(ask(&own, 5).await.0, 403);
        crate::db::set_nats_key("beast", &key.public())
            .await
            .unwrap();
        assert_eq!(ask(&own, 5).await.0, 200);
        crate::db::revoke_unjoined_node("beast").await.unwrap();
        assert_eq!(ask(&own, 5).await.0, 403);
        crate::db::node_removal::delete("beast", true)
            .await
            .unwrap();
        assert_eq!(ask(&own, 5).await.0, 403);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn linux_agentless_self_enroll_adopts_agent_in_place(app: Application) {
        use orbit_hub_test_support::{HubRequests as _, SERVING_NODE};
        use std::net::Ipv4Addr;

        let now = chrono::Utc::now();
        let worker_ip = Ipv4Addr::new(10, 44, 0, 50);
        let tablet_ip = Ipv4Addr::new(10, 44, 0, 51);
        crate::db::access::insert_operator_node(
            "linux-worker",
            &worker_ip.to_string(),
            "linux",
            now,
        )
        .await
        .unwrap();
        crate::db::access::insert_operator_node("tablet-1", &tablet_ip.to_string(), "ipados", now)
            .await
            .unwrap();
        crate::db::node_settings::set_wireguard_key(
            "linux-worker",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        )
        .await
        .unwrap();
        crate::db::node_settings::set_lan_ip("linux-worker", Some(Ipv4Addr::new(10, 0, 0, 20)))
            .await
            .unwrap();
        crate::db::set_role("linux-worker", "app-dev", "active", now)
            .await
            .unwrap();
        crate::db::access::add_grant("tablet-1", "linux-worker", now)
            .await
            .unwrap();
        crate::db::access::add_grant("linux-worker", SERVING_NODE, now)
            .await
            .unwrap();
        crate::db::conn::upsert_node_env(
            "linux-worker",
            "env-linux-worker",
            "linux-worker",
            "http://10.44.0.50:3000",
            "admin-session",
            None,
            Some(true),
            now,
        )
        .await
        .unwrap();
        let session_id = crate::db::conn::insert_node_issuing(
            "linux-worker",
            "tablet-1",
            "tablet-on-worker",
            "orbit-held-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            now,
        )
        .await
        .unwrap();
        crate::db::conn::set_node_held(session_id, "sess-1", "held-token", now)
            .await
            .unwrap();

        // node:add still refuses this existing agentless Linux record: it is not the serving host
        // and can_reenroll requires agent=true with no WireGuard key.
        let add = app
            .post("/api/v1/nodes")
            .json(json!({
                "name": "linux-worker",
                "host": "10.0.0.20",
                "wireguard_ip": "10.44.0.50",
                "ssh_host_fingerprint": FP,
            }))
            .await;
        add.assert_status(StatusCode::CONFLICT);
        let add: serde_json::Value = add.json();
        assert_eq!(add["error"]["code"], "node.exists");

        let enrolled = app
            .post("/api/v1/nodes/whoami/enroll")
            .with_ip(worker_ip)
            .await;
        enrolled.assert_ok();
        let enrolled: serde_json::Value = enrolled.json();
        assert_eq!(enrolled["data"]["node"], "linux-worker");
        assert_eq!(enrolled["data"]["ip"], "10.44.0.50");
        assert_eq!(enrolled["data"]["platform"], "linux");
        assert_eq!(enrolled["data"]["agent"], true);
        assert!(
            enrolled["credentials"]["nats_seed"]
                .as_str()
                .unwrap()
                .starts_with("SU")
        );

        let stored = crate::db::get_node("linux-worker").await.unwrap().unwrap();
        assert!(stored.agent);
        assert!(stored.nats_key.is_some());
        assert_eq!(stored.host, "10.44.0.50");
        assert_eq!(stored.wireguard_ip.as_deref(), Some("10.44.0.50"));
        assert_eq!(
            stored.wireguard_public_key.as_deref(),
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        );
        assert_eq!(stored.lan_ip.as_deref(), Some("10.0.0.20"));
        assert!(
            stored
                .roles
                .iter()
                .any(|r| r.role == "app-dev" && r.status == "active"),
            "roles stay: {:?}",
            stored.roles
        );
        let (can_access, accessible_by) =
            crate::db::access::grants_of("linux-worker").await.unwrap();
        assert_eq!(can_access, vec![SERVING_NODE]);
        assert_eq!(accessible_by, vec!["tablet-1"]);
        let env = crate::db::conn::node_env("linux-worker")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(env.environment_id, "env-linux-worker");
        assert!(env.is_primary_agent);
        let sessions = crate::db::conn::all_node_sessions_for_serving("linux-worker")
            .await
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].consumer, "tablet-1");
        assert_eq!(sessions[0].status, "held");
        assert_eq!(sessions[0].session_id.as_deref(), Some("sess-1"));
        let tool = crate::db::tools::find(
            "linux-worker",
            crate::db::tools::ORBIT_MANAGER,
            crate::db::tools::AGENT_PACKAGE,
        )
        .await
        .unwrap();
        assert!(tool.is_some());
        assert!(
            crate::db::list_operations(&crate::db::OperationFilter::default(), 10)
                .await
                .unwrap()
                .is_empty()
        );

        crate::db::record_version("linux-worker", "1.0.0")
            .await
            .unwrap();
        let refused = app
            .post("/api/v1/nodes/whoami/enroll")
            .with_ip(worker_ip)
            .await;
        refused.assert_status(StatusCode::CONFLICT);
        let refused: serde_json::Value = refused.json();
        assert_eq!(refused["error"]["code"], "node.already_enrolled");
        assert!(refused.get("credentials").is_none());
        let env = crate::db::conn::node_env("linux-worker")
            .await
            .unwrap()
            .unwrap();
        assert!(env.is_primary_agent, "a refused re-enroll keeps Conn state");
    }

    fn stored_broker_app() -> Application {
        crate::app::testing_with(stored_broker)
    }

    fn stored_broker(state: &mut crate::AppState) {
        let stored = crate::db::broker::BrokerSettings::new(
            crate::db::broker::BrokerOwner::External,
            "nats://127.0.0.1:4322",
            "nats://10.8.0.1:4323",
        )
        .unwrap();
        state.broker = std::sync::Arc::new(orbit_hub_core::EffectiveBroker::from_stored(&stored));
    }

    #[laravel::test(app = stored_broker_app)]
    async fn whoami_and_self_enroll_return_the_effective_brokers_agent_url(app: Application) {
        use orbit_hub_test_support::HubRequests as _;
        use std::net::Ipv4Addr;

        let mac_ip = Ipv4Addr::new(10, 44, 0, 42);
        crate::db::access::insert_operator_node(
            "nicks-mac",
            &mac_ip.to_string(),
            "macos",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let who: serde_json::Value = app.get("/api/v1/nodes/whoami").with_ip(mac_ip).await.json();
        assert_eq!(who["data"]["nats_url"], "nats://10.8.0.1:4323");
        let enrolled = app
            .post("/api/v1/nodes/whoami/enroll")
            .with_ip(mac_ip)
            .await;
        enrolled.assert_ok();
        let enrolled: serde_json::Value = enrolled.json();
        assert_eq!(enrolled["data"]["nats_url"], "nats://10.8.0.1:4323");
    }

    const HUB_URL: &str = "https://hub.example.com:8443";

    fn hub_url_app() -> Application {
        crate::app::testing_with(|state| state.hub_url = Some(HUB_URL.into()))
    }

    /// The members of `value`, sorted.
    fn members(value: &serde_json::Value) -> Vec<&str> {
        let mut names: Vec<_> = value.as_object().unwrap().keys().collect();
        names.sort_unstable();
        names.into_iter().map(String::as_str).collect()
    }

    /// A peer asks who it is and enrolls. `hub_url` is what both answers name; every other member stays as it was.
    async fn whoami_and_enroll_answer(app: &Application, hub_url: Option<&str>) {
        use orbit_hub_test_support::HubRequests as _;
        use std::net::Ipv4Addr;

        let ip = Ipv4Addr::new(10, 44, 0, 42);
        let now = chrono::Utc::now();
        crate::db::access::insert_operator_node("nicks-mac", &ip.to_string(), "macos", now)
            .await
            .unwrap();
        let who: serde_json::Value = app.get("/api/v1/nodes/whoami").with_ip(ip).await.json();
        let enrolled = app.post("/api/v1/nodes/whoami/enroll").with_ip(ip).await;
        enrolled.assert_ok();
        let enrolled: serde_json::Value = enrolled.json();

        let mut known = vec![
            "agent",
            "hub_public_key",
            "id",
            "ip",
            "nats_url",
            "node",
            "platform",
            "subject_prefix",
        ];
        known.extend(hub_url.map(|_| "hub_url"));
        known.sort_unstable();
        assert_eq!(members(&enrolled["data"]), known);
        known.push("online");
        known.sort_unstable();
        assert_eq!(members(&who["data"]), known);
        for answer in [&who, &enrolled] {
            assert_eq!(
                answer["data"].get("hub_url"),
                hub_url.map(|url| json!(url)).as_ref()
            );
            assert_eq!(answer["data"]["nats_url"], "nats://127.0.0.1:4222");
        }

        assert_eq!(members(&enrolled), ["credentials", "data"]);
        assert_eq!(
            members(&enrolled["credentials"]),
            ["nats_seed", "node_seed"]
        );
        let seed = enrolled["credentials"]["nats_seed"].as_str().unwrap();
        assert_eq!(enrolled["credentials"]["node_seed"], seed);
        assert!(seed.starts_with("SU"));

        // No other answer holds a seed, also none that comes after it was issued.
        assert_eq!(members(&who), ["data"]);
        for path in [
            "/api/v1/nodes/whoami",
            "/api/v1/nodes",
            "/api/v1/nodes/nicks-mac",
        ] {
            let request = app.get(path);
            let answer = if path.ends_with("whoami") {
                request.with_ip(ip).await
            } else {
                request.await
            };
            answer.assert_ok();
            let answer: serde_json::Value = answer.json();
            let answer = answer.to_string();
            assert!(!answer.contains(seed), "{path} holds the seed");
            assert!(!answer.contains("_seed"), "{path} names a seed");
        }
    }

    #[laravel::test(app = hub_url_app)]
    async fn whoami_and_self_enroll_name_the_configured_hub_url_and_the_seed_twice(
        app: Application,
    ) {
        whoami_and_enroll_answer(&app, Some(HUB_URL)).await;
    }

    #[laravel::test(app = crate::app::testing)]
    async fn whoami_and_self_enroll_name_no_hub_url_when_none_is_configured(app: Application) {
        whoami_and_enroll_answer(&app, None).await;
    }

    #[laravel::test(app = hub_url_app)]
    async fn new_credentials_add_the_node_seed_alone(app: Application) {
        use orbit_hub_test_support::HubRequests as _;

        let now = chrono::Utc::now();
        crate::db::insert_node("a", "10.0.0.2", &[], now)
            .await
            .unwrap();
        let (first, _) = crate::nats_auth::issue_node_key();
        crate::db::set_nats_key("a", &first).await.unwrap();
        crate::presence::test_heartbeat("a", now).await.unwrap();

        let shown: serde_json::Value = app.get("/api/v1/nodes").await.json();
        let issued = app.post("/api/v1/nodes/a/credentials").await;
        issued.assert_ok();
        let issued: serde_json::Value = issued.json();
        assert_eq!(members(&issued["credentials"]), ["nats_seed", "node_seed"]);
        let seed = issued["credentials"]["nats_seed"].as_str().unwrap();
        assert_eq!(issued["credentials"]["node_seed"], seed);
        assert!(seed.starts_with("SU"));
        assert_ne!(issued["data"]["nats_key"], first);
        // `data` stays the Node: what a list shows of it, without its drift, and neither the origin nor a seed.
        let listed = shown["data"].as_array().unwrap();
        let listed = listed.iter().find(|node| node["name"] == "a").unwrap();
        let mut known = members(listed);
        known.retain(|&name| name != "drift");
        assert_eq!(members(&issued["data"]), known);
        assert!(!known.contains(&"hub_url"));
        assert!(!issued["data"].to_string().contains(seed));
    }

    /// `transport` is the way that reaches the node now, whatever `online` says of it.
    #[laravel::test(app = crate::app::testing)]
    async fn node_views_name_the_live_transport_or_none(app: Application) {
        use orbit_hub_test_support::HubRequests as _;

        let state = laravel::container::resolve::<crate::AppState>()
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let conn = |id| crate::presence::ConnId::new("test", id);
        let names = ["bus", "both", "nats", "grace", "offline", "unseen"];
        for (at, name) in names.into_iter().enumerate() {
            crate::db::insert_node(name, "10.0.0.1", &[], now)
                .await
                .unwrap();
            // The bus is only for a node that holds a key.
            crate::db::set_nats_key(name, &format!("key-{name}"))
                .await
                .unwrap();
            if !matches!(name, "bus" | "unseen") {
                crate::presence::test_connect(&state, name, conn(at as u64), now).await;
            }
        }
        crate::db::access::insert_operator_node("agentless", "10.44.0.42", "macos", now)
            .await
            .unwrap();
        crate::presence::test_bus(&state, "bus", Some(1)).await;
        crate::presence::test_bus(&state, "both", Some(2)).await;
        crate::presence::test_disconnect(&state, "grace", &conn(3));
        crate::presence::test_go_offline(&state, "offline", now).await;

        let expect = async |expected: &[(&str, bool, Option<&str>)]| {
            let listed: serde_json::Value = app.get("/api/v1/nodes").await.json();
            let listed = listed["data"].as_array().unwrap();
            for (name, online, transport) in expected {
                let shown = app.get(format!("/api/v1/nodes/{name}")).await;
                let shown: serde_json::Value = shown.json();
                let listed = listed.iter().find(|node| node["name"] == *name).unwrap();
                for view in [&shown["data"], listed] {
                    assert_eq!(view["online"], *online, "{name}");
                    // Null, never absent.
                    assert_eq!(view.get("transport"), Some(&json!(transport)), "{name}");
                }
            }
        };
        expect(&[
            ("bus", true, Some("bus")),
            ("both", true, Some("bus")),
            ("nats", true, Some("nats")),
            ("grace", true, None),
            ("offline", false, None),
            ("unseen", false, None),
            ("agentless", false, None),
        ])
        .await;

        // It follows the connections: off the bus the node is on NATS again.
        crate::presence::test_bus(&state, "both", None).await;
        crate::presence::test_bus(&state, "bus", None).await;
        expect(&[("both", true, Some("nats")), ("bus", false, None)]).await;
    }

    #[laravel::test(app = crate::app::testing)]
    async fn self_enroll_issues_no_new_key_to_an_enrolled_node_without_approval(app: Application) {
        use orbit_hub_test_support::{HubRequests as _, SERVING_NODE};
        use std::net::Ipv4Addr;

        let mac_ip = Ipv4Addr::new(10, 44, 0, 42);
        crate::db::access::insert_operator_node(
            "nicks-mac",
            &mac_ip.to_string(),
            "macos",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let enroll = || app.post("/api/v1/nodes/whoami/enroll").with_ip(mac_ip);
        let key = async || {
            let node = crate::db::get_node("nicks-mac").await.unwrap().unwrap();
            node.nats_key.unwrap()
        };

        // Until its agent connects, the node holds no working identity: a lost seed is issued again.
        enroll().await.assert_ok();
        let first = key().await;
        enroll().await.assert_ok();
        let second = key().await;
        assert_ne!(first, second);
        let named = json!({"primary_user": "nick"});
        enroll().json(named).await.assert_ok();
        let second = key().await;

        // The agent connected with its key. The node is enrolled.
        crate::db::record_version("nicks-mac", "1.0.0")
            .await
            .unwrap();
        for body in [None, Some(json!({})), Some(json!({"reenroll": false}))] {
            let request = match body {
                Some(body) => enroll().json(body),
                None => enroll(),
            };
            let refused = request.await;
            refused.assert_status(StatusCode::CONFLICT);
            let refused: serde_json::Value = refused.json();
            assert_eq!(refused["error"]["code"], "node.already_enrolled");
            assert!(refused.get("credentials").is_none());
        }
        enroll()
            .json(json!({"reenroll": "yes"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // Asking for re-enrollment is not enough without Hub authority.
        let refused = enroll().json(json!({"reenroll": true})).await;
        refused.assert_status(StatusCode::FORBIDDEN);
        let refused: serde_json::Value = refused.json();
        assert_eq!(refused["error"]["code"], "node_access.required");
        assert_eq!(key().await, second, "every refusal keeps the node's key");

        // A grant to the Hub node approves it.
        crate::db::access::add_grant("nicks-mac", SERVING_NODE, chrono::Utc::now())
            .await
            .unwrap();
        let enrolled = enroll()
            .json(json!({"reenroll": true, "primary_user": "other"}))
            .await;
        enrolled.assert_ok();
        let node = crate::db::get_node("nicks-mac").await.unwrap().unwrap();
        assert_eq!(node.login_user.as_deref(), Some("nick"));
        let enrolled: serde_json::Value = enrolled.json();
        assert!(
            enrolled["credentials"]["nats_seed"]
                .as_str()
                .unwrap()
                .starts_with("SU")
        );
        assert_ne!(key().await, second);
    }

    fn pool_expand_agent() -> Application {
        const GIB: u64 = 1024 * 1024 * 1024;
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                orbit_proto::action::NODE_POOL_EXPAND => {
                    let pool = params["pool"].as_str().unwrap().to_owned();
                    let size = params["size"].as_u64().unwrap();
                    if pool == "fail-pool" {
                        return Err(crate::operations::JobError::coded(
                            "storage.pool_shrink_unsupported",
                            "target size must be larger",
                        ));
                    }
                    Ok(json!({
                        "pool": pool,
                        "driver": "btrfs",
                        "previous_size_bytes": 5 * GIB,
                        "new_size_bytes": size,
                        "used_bytes": 512 * 1024 * 1024_u64,
                        "total_bytes": size,
                    }))
                }
                other => panic!("unexpected action {other}"),
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = pool_expand_agent)]
    async fn pool_expand_validates_expands_and_syncs_release_pool_size_setting(app: Application) {
        use orbit_hub_test_support::{TestState, finished};

        const GIB: u64 = 1024 * 1024 * 1024;
        let s: TestState = state(&app).await;
        let agent = s.bus.agent().unwrap();
        crate::db::insert_node("prod-1", "10.0.0.10", &[], chrono::Utc::now())
            .await
            .unwrap();
        crate::db::record_seal_key("prod-1", &agent.seal_key("prod-1"))
            .await
            .unwrap();
        crate::presence::test_seen("prod-1", "test", chrono::Utc::now())
            .await
            .unwrap();
        crate::db::access::insert_operator_node("mac-1", "10.44.0.70", "macos", chrono::Utc::now())
            .await
            .unwrap();

        // Validation failures (< 1 GiB, bad pool name, unknown field).
        for bad in [
            json!({"size": 100}),
            json!({"pool": "Bad_Name", "size": 10 * GIB}),
            json!({"size": 10 * GIB, "extra": true}),
        ] {
            let (status, _) = call(
                &s,
                Method::POST,
                "/api/v1/nodes/prod-1/pools/expand",
                Some(bad),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }

        // Unknown node -> 404.
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/missing/pools/expand",
            Some(json!({"size": 10 * GIB})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Non-Linux / unmanaged node -> 422 operation.kind_unavailable.
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/mac-1/pools/expand",
            Some(json!({"size": 10 * GIB})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "operation.kind_unavailable");

        // Default pool (`orbit-releases`): succeeds and updates node RoleSettings.release_pool_size.
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/prod-1/pools/expand",
            Some(json!({"size": 10 * GIB})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "node.pool_expand");
        assert_eq!(body["data"]["input"]["pool"], "orbit-releases");
        let op_id = body["data"]["id"].as_str().unwrap();
        let done = finished(&s, op_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["pool"], "orbit-releases");
        assert_eq!(done["result"]["new_size_bytes"], 10 * GIB);
        let stored = crate::db::get_node("prod-1").await.unwrap().unwrap();
        assert_eq!(stored.settings.release_pool_size, Some(10 * GIB));

        // Expanding another named pool succeeds without changing release_pool_size.
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/prod-1/pools/expand",
            Some(json!({"pool": "custom-btrfs", "size": 12 * GIB})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let stored = crate::db::get_node("prod-1").await.unwrap().unwrap();
        assert_eq!(stored.settings.release_pool_size, Some(10 * GIB));

        // Agent failure leaves Operation failed and release_pool_size unchanged.
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/prod-1/pools/expand",
            Some(json!({"pool": "fail-pool", "size": 12 * GIB})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        let stored = crate::db::get_node("prod-1").await.unwrap().unwrap();
        assert_eq!(stored.settings.release_pool_size, Some(10 * GIB));
    }
}
