//! `node:update`, `node:settings`, and `node:role:relocate`.
//!
//! - `PATCH /nodes/{node}` with `name`, `platform` or `wireguard_public_key`. A node's name is its agent's NATS identity
//!   (subjects, consumer, permissions), so only a node whose agent never connected (an operator device) is renamed. The
//!   WireGuard key is set only for an operator device: a Linux node's agent makes its own key.
//! - `POST /nodes/{node}/roles/{role}/relocate` with `force: true` and an optional `from`: moves `gateway`,
//!   `websocket`, or `ingress` to `{node}` (Operation `node.role_relocate`, [`crate::operations::relocate`]).
//!
//! Ported from Orbit's `UpdateNodeRequest`, `UpdateNodeAction::record`, `SetNodeWireGuardKeyRequest` and
//! `SetNodeWireGuardKeyAction`, `RelocateNodeRoleRequest` and `NodeRoleRelocateInput::prepare`. Left out with their
//! features: `reboot_hold`, `primary_agent`, `apps`, `nested_fleet`, `instance_host` and `ci`.

use axum::{Extension, Json, body::Bytes, extract::Path, http::StatusCode, response::Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{container::Inject, http::middleware::Timeout};
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, accepted,
    nodes::{
        assigned_role_conflict, check_address_available, check_managed_node_eligible, check_role,
        check_role_mutable, claim_node_operation, ensure_no_running_node_operation, find_node,
        valid_name, view,
    },
};
use crate::{
    AppState, access,
    db::{self, node_settings as sdb},
    operations::{self, relocate},
};

pub fn routes(route: &mut super::Api<'_>) {
    route
        .patch("node:update", "/nodes/{node}", update)
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
    route.patch("node:settings", "/nodes/{node}/settings", settings);
    route.post(
        "node:role:relocate",
        "/nodes/{node}/roles/{role}/relocate",
        relocate,
    );
}

/// The platforms a node runs: Linux for a managed node, macOS or iPadOS for an operator device.
pub const PLATFORMS: &[&str] = &["linux", "macos", "ipados"];

/// A JSON object body with only `allowed` keys, as Orbit's `TopLevelJsonObjectInspector` reads it. An empty body is
/// an empty object.
fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
    let map = json_object(body)?;
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(ApiError::validation(
            "body",
            format!("unknown field {key}; fields are {}", allowed.join(", ")),
        ));
    }
    Ok(map)
}

fn json_object(body: &[u8]) -> ApiResult<Map<String, Value>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let Value::Object(map) =
        serde_json::from_slice(body).map_err(|e| ApiError::validation("body", e.to_string()))?
    else {
        return Err(ApiError::validation("body", "must be a JSON object"));
    };
    Ok(map)
}

fn string<'a>(map: &'a Map<String, Value>, key: &str) -> ApiResult<Option<&'a str>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be a string."),
        )),
    }
}

/// A WireGuard public key: canonical base64 of exactly 32 bytes.
pub fn canonical_key(key: &str) -> bool {
    STANDARD
        .decode(key)
        .is_ok_and(|bytes| bytes.len() == 32 && STANDARD.encode(&bytes) == key)
}

/// Known fields inside `PATCH /nodes/{node}` / `POST /nodes/{node}/roles` `settings`.
const SETTINGS_KEYS: &[&str] = &[
    "caddy_http_port",
    "caddy_https_port",
    "instance_project",
    "instance_pool",
    "zfs_parent_dataset",
    "zfs_arc_max",
    "mailpit_smtp_port",
    "mailpit_ui_port",
];

fn opt_u16(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<u16>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .map(|p| Some(Some(p)))
            .ok_or_else(|| {
                ApiError::validation(key, format!("The {key} field must be a port number."))
            }),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be a port number or null."),
        )),
    }
}

fn opt_u64(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<u64>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Number(n)) => n.as_u64().map(|v| Some(Some(v))).ok_or_else(|| {
            ApiError::validation(
                key,
                format!("The {key} field must be a non-negative integer."),
            )
        }),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be an integer or null."),
        )),
    }
}

fn opt_string(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<String>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be a string or null."),
        )),
    }
}

/// Validates and merges a JSON `settings` patch into `current.settings`.
///
/// Refuses changing `instance_project`, `instance_pool`, or `zfs_parent_dataset` while the node
/// already holds an `active`, `pending`, or `removing` `app-dev` role (`409 node.role_active`),
/// because changing the project, pool, or ZFS dataset underneath an active container host would
/// orphan existing containers.
pub(super) fn apply_settings_patch(
    current: &db::Node,
    raw: &Value,
) -> ApiResult<orbit_proto::RoleSettings> {
    let Value::Object(map) = raw else {
        return Err(ApiError::validation(
            "settings",
            "The settings field must be a JSON object.",
        ));
    };
    if let Some(key) = map.keys().find(|k| !SETTINGS_KEYS.contains(&k.as_str())) {
        return Err(ApiError::validation(
            "settings",
            format!(
                "unknown setting {key}; settings are {}",
                SETTINGS_KEYS.join(", ")
            ),
        ));
    }
    let mut next = current.settings.clone();
    if let Some(v) = opt_u16(map, "caddy_http_port")? {
        next.caddy_http_port = v;
    }
    if let Some(v) = opt_u16(map, "caddy_https_port")? {
        next.caddy_https_port = v;
    }
    if let Some(v) = opt_string(map, "instance_project")? {
        next.instance_project = v;
    }
    if let Some(v) = opt_string(map, "instance_pool")? {
        next.instance_pool = v;
    }
    if let Some(v) = opt_string(map, "zfs_parent_dataset")? {
        next.zfs_parent_dataset = v;
    }
    if let Some(v) = opt_u64(map, "zfs_arc_max")? {
        next.zfs_arc_max = v;
    }
    if let Some(v) = opt_u16(map, "mailpit_smtp_port")? {
        next.mailpit_smtp_port = v;
    }
    if let Some(v) = opt_u16(map, "mailpit_ui_port")? {
        next.mailpit_ui_port = v;
    }
    if let Err(err) = next.validate() {
        return Err(ApiError::validation(err.field, err.message));
    }
    let storage_changed = next.instance_project != current.settings.instance_project
        || next.instance_pool != current.settings.instance_pool
        || next.zfs_parent_dataset != current.settings.zfs_parent_dataset;
    if storage_changed
        && current.roles.iter().any(|r| {
            r.role == "app-dev" && matches!(r.status.as_str(), "active" | "pending" | "removing")
        })
    {
        return Err(ApiError::conflict(
            "node.role_active",
            format!(
                "remove app-dev on node {} before changing instance_project, instance_pool, or zfs_parent_dataset",
                current.name
            ),
        ));
    }
    Ok(next)
}

async fn update(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let body = object(
        &body,
        &[
            "name",
            "platform",
            "wireguard_ip",
            "lan_ip",
            "wireguard_public_key",
            "settings",
        ],
    )?;
    update_node(&state, &caller, &node, body).await
}

async fn settings(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let settings = json_object(&body)?;
    update_node(
        &state,
        &caller,
        &node,
        Map::from_iter([("settings".into(), Value::Object(settings))]),
    )
    .await
}

async fn update_node(
    state: &AppState,
    caller: &access::Caller,
    node: &str,
    body: Map<String, Value>,
) -> ApiResult<Json<Value>> {
    if body.is_empty() {
        return Err(ApiError::validation(
            "body",
            "The request body must contain at least one of name, platform, lan_ip, wireguard_ip, wireguard_public_key, or settings.",
        ));
    }
    let requested_name = string(&body, "name")?;
    let mut names = vec![node.to_owned()];
    if let Some(new) = requested_name.filter(|name| *name != node) {
        names.push(new.to_owned());
    }
    let _claim = claim_node_operation(state, &names)?;
    let _access_claim = if requested_name.is_some() || body.contains_key("wireguard_ip") {
        Some(
            state
                .locks
                .claim_revoking(names.iter().map(String::as_str))
                .await?,
        )
    } else {
        None
    };
    let current = find_node(node).await?;
    ensure_no_running_node_operation(node).await?;
    // A value equal to the stored one is no change.
    let name = requested_name.filter(|n| *n != current.name);
    let platform = string(&body, "platform")?.filter(|p| *p != current.platform);
    let key = string(&body, "wireguard_public_key")?
        .filter(|k| current.wireguard_public_key.as_deref() != Some(*k));
    let address = match string(&body, "wireguard_ip")? {
        Some(raw) => {
            super::require_access(state, caller, &access::Scope::Gateway).await?;
            let address = access::WireGuardNetwork::configured()
                .address(raw)
                .ok_or_else(|| {
                    ApiError::validation(
                        "wireguard_ip",
                        "Enter a host address inside ORBIT_WIREGUARD_CIDR.",
                    )
                })?
                .to_string();
            (current.wireguard_ip.as_deref() != Some(&address)).then_some(address)
        }
        None => None,
    };
    if address.is_some() && state.serving_node.as_deref() == Some(node) {
        return Err(ApiError::conflict(
            "node.serving_host",
            "The serving host's address is configured by the Gateway.",
        ));
    }
    if address.is_some()
        && current.agent
        && (current.platform == "linux" || platform == Some("linux"))
    {
        return Err(ApiError::conflict(
            "node.wireguard_ip_managed",
            format!("The agent on node {node} manages its WireGuard address."),
        ));
    }
    let lan_ip = match body.get("lan_ip") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => {
            let ip = value
                .as_str()
                .and_then(|value| value.parse::<std::net::Ipv4Addr>().ok())
                .filter(|ip| {
                    !ip.is_unspecified()
                        && !ip.is_loopback()
                        && !ip.is_multicast()
                        && !ip.is_broadcast()
                })
                .ok_or_else(|| {
                    ApiError::validation("lan_ip", "Enter a unicast IPv4 address or null.")
                })?;
            Some(Some(ip.to_string()))
        }
    }
    .filter(|ip| ip != &current.lan_ip);
    let settings = match body.get("settings") {
        None => None,
        Some(raw) => {
            let next = apply_settings_patch(&current, raw)?;
            (next != current.settings).then_some(next)
        }
    };
    if let Some(n) = name
        && !valid_name(n)
    {
        return Err(ApiError::validation(
            "name",
            "The name field must be 1 to 63 letters, digits, - or _.",
        ));
    }
    if let Some(p) = platform
        && !PLATFORMS.contains(&p)
    {
        return Err(ApiError::validation(
            "platform",
            format!(
                "The selected platform is invalid; platforms are {}.",
                PLATFORMS.join(", ")
            ),
        ));
    }
    if let Some(k) = key
        && !canonical_key(k)
    {
        return Err(ApiError::validation(
            "wireguard_public_key",
            "The WireGuard public key must be canonical base64 for exactly 32 bytes.",
        ));
    }
    // Orbit's rule: enrollment observes a managed node's platform, so only a node whose agent never connected and that
    // holds no role takes one here.
    if platform.is_some() {
        check_platform_change(&current)?;
    }
    let hub = |n: &db::Node| n.roles.iter().any(|r| r.role == "vpn");
    if let Some(k) = key {
        if platform.unwrap_or(&current.platform) == "linux" {
            return Err(ApiError::conflict(
                "node.wireguard_key_managed",
                format!("node {node} runs Linux: its agent makes and keeps its own WireGuard key"),
            ));
        }
        if hub(&current) {
            return Err(ApiError::conflict(
                "node.wireguard_key_hub",
                format!("node {node} is the vpn node: the hub keeps its own WireGuard key"),
            ));
        }
        if let Some(holder) = sdb::node_by_wireguard_key(k).await?
            && holder != current.name
        {
            let holder = find_node(&holder).await?;
            return Err(if hub(&holder) {
                ApiError::conflict(
                    "node.wireguard_key_hub",
                    "this WireGuard key is the hub's key",
                )
            } else {
                ApiError::conflict(
                    "node.wireguard_key_taken",
                    format!("node {} already has this WireGuard key", holder.name),
                )
            });
        }
    }
    if let Some(new) = name {
        if state.serving_node.as_deref() == Some(node) {
            return Err(ApiError::conflict(
                "node.serving_host",
                "The Gateway's serving host cannot be renamed.",
            ));
        }
        check_rename(&current)?;
        if db::get_node(new).await?.is_some() {
            return Err(ApiError::validation(
                "name",
                format!("The name [{new}] is already registered."),
            ));
        }
        // Renaming moves even Operations that do not take a Node lock.
        if sdb::has_running_operation(node).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
    }
    let caddy_ports_changed = settings.as_ref().is_some_and(|next| {
        next.caddy_http_port != current.settings.caddy_http_port
            || next.caddy_https_port != current.settings.caddy_https_port
    });
    if (lan_ip.is_some() || address.is_some() || caddy_ports_changed)
        && let Some(cluster) = db::clusters::for_member(&current.name).await?
        && ((cluster.state == db::clusters::State::Active && cluster.has_router())
            || cluster
                .router_status
                .as_deref()
                .is_some_and(|status| status != "active"))
    {
        return Err(ApiError::conflict(
            "cluster.router_change_required",
            "Deactivate the Cluster and finish its Router changes before changing a member's addresses or Caddy ports.",
        ));
    }
    if name.is_some() || address.is_some() {
        if db::node_removal::claimed(&current.name).await? {
            return Err(ApiError::conflict(
                "node.removing",
                format!("Node {node} is being removed."),
            ));
        }
        if let Some(address) = &address {
            check_address_available(&current.name, address).await?;
        }
        access::revoke_identity(state, &current.name, access::Revocation::Identity).await?;
    }
    let unchanged = name.is_none()
        && platform.is_none()
        && key.is_none()
        && settings.is_none()
        && address.is_none()
        && lan_ip.is_none();
    let renamed = name.unwrap_or(&current.name).to_owned();
    super::transaction(async || {
        if name.is_some() || platform.is_some() {
            // Presence intake can record the first check-in after the request read the node.
            let fresh = find_node(&current.name).await?;
            if platform.is_some() {
                check_platform_change(&fresh)?;
            }
            if name.is_some() {
                check_rename(&fresh)?;
            }
        }
        if let Some(p) = platform {
            sdb::set_platform(&current.name, p).await?;
        }
        if let Some(k) = key {
            if db::vpn::peer_by_key(k).await?.is_some() {
                return Err(ApiError::conflict(
                    "node.wireguard_key_taken",
                    "This WireGuard key belongs to a staged peer.",
                ));
            }
            sdb::set_wireguard_key(&current.name, k).await?;
        }
        if let Some(next) = &settings {
            sdb::set_settings(&current.name, next).await?;
        }
        if let Some(address) = &address {
            check_address_available(&current.name, address).await?;
            sdb::set_wireguard_address(&current.name, address).await?;
        }
        if let Some(ip) = &lan_ip {
            if let Some(ip) = ip
                && let Some(cluster) = db::clusters::for_member(&current.name).await?
                && db::clusters::lan_ip_holder(cluster.id, &current.name, ip)
                    .await?
                    .is_some()
            {
                return Err(ApiError::conflict(
                    "cluster.lan_ip_conflict",
                    "Another member of the Cluster has the same LAN address.",
                ));
            }
            sdb::set_lan_ip(&current.name, ip.as_deref()).await?;
        }
        if let Some(new) = name {
            sdb::rename(&current.name, new).await?;
        }
        Ok(())
    })
    .await?;
    if key.is_some() || address.is_some() || name.is_some() {
        crate::vpn::refresh(state).await;
    }
    let n = find_node(&renamed).await?;
    let tools = db::tools::list(&n.name).await?;
    let mut reply = json!({"data": view(state, n, &tools, false)});
    if unchanged {
        // Orbit's `UpdateNodeResult::Unchanged`: nothing was written.
        reply["meta"] = json!({"skipped": "node.unchanged"});
    }
    Ok(Json(reply))
}

fn check_platform_change(node: &db::Node) -> ApiResult<()> {
    if node.has_checked_in() || !node.roles.is_empty() {
        return Err(ApiError::conflict(
            "node.platform_managed",
            format!(
                "only an unmanaged node, whose agent never connected and that holds no role, takes a platform; node {} is managed",
                node.name
            ),
        ));
    }
    Ok(())
}

fn check_rename(node: &db::Node) -> ApiResult<()> {
    let name = &node.name;
    if node.has_checked_in() {
        return Err(ApiError::conflict(
            "node.rename_managed",
            format!(
                "node {name}'s agent connects as {name}: its name is the agent's NATS identity and stays"
            ),
        ));
    }
    Ok(())
}

async fn relocate(
    state: Inject<AppState>,
    Path((node, role)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let target = find_node(&node).await?;
    let body = object(&body, &["force", "from"])?;
    check_role(&role)?;
    let force = match body.get("force") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(ApiError::validation(
                "force",
                "The force field must be true or false.",
            ));
        }
    };
    let from = string(&body, "from")?;
    if !relocate::RELOCATABLE.contains(&role.as_str()) {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] cannot be relocated; relocatable roles are {}.",
                relocate::RELOCATABLE.join(", ")
            ),
        ));
    }
    check_role_mutable(&role)?;
    if !force {
        return Err(ApiError::validation(
            "force",
            "Use force to relocate this node role.",
        ));
    }
    let holders = sdb::role_holders(&role).await?;
    if holders.is_empty() {
        return Err(ApiError::validation(
            "role",
            format!("Role [{role}] is not assigned."),
        ));
    }
    let source = match from {
        Some(f) => {
            find_node(f).await?;
            if !holders.iter().any(|(n, _)| n == f) {
                return Err(ApiError::validation(
                    "from",
                    format!("The source does not own this transfer: node {f} has no role {role}."),
                ));
            }
            f.to_owned()
        }
        None => match holders.as_slice() {
            [(only, _)] => only.clone(),
            _ => {
                return Err(ApiError::validation(
                    "from",
                    format!("Role [{role}] is on several nodes; name the one it leaves with from."),
                ));
            }
        },
    };
    if source == target.name {
        return Err(ApiError::validation(
            "from",
            "The source does not own this transfer: the role is already on this node.",
        ));
    }
    if target.roles.iter().any(|r| r.role == role) {
        return Err(ApiError::conflict(
            "role.exists",
            format!("node {node} already has role {role}"),
        ));
    }
    if let Some(other) = assigned_role_conflict(&role, &target.roles) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.role_conflict",
            format!("Role [{role}] conflicts with assigned role [{other}]."),
        ));
    }
    let source_node = find_node(&source).await?;
    check_managed_node_eligible(
        &source_node,
        "Role relocation requires two managed Linux Nodes.",
    )?;
    check_managed_node_eligible(&target, "Role relocation requires two managed Linux Nodes.")?;
    let status = holders
        .iter()
        .find(|(n, _)| *n == source)
        .map(|(_, s)| s.as_str());
    if status != Some("active") {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] cannot relocate from status [{}].",
                status.unwrap_or("none")
            ),
        ));
    }
    let claim = claim_node_operation(&state, &[source.clone(), node.clone()])?;
    let op = super::transaction(async || {
        ensure_no_running_node_operation(&source).await?;
        ensure_no_running_node_operation(&node).await?;
        let current_source = find_node(&source).await?;
        let current_target = find_node(&node).await?;
        check_managed_node_eligible(
            &current_source,
            "Role relocation requires two managed Linux Nodes.",
        )?;
        check_managed_node_eligible(
            &current_target,
            "Role relocation requires two managed Linux Nodes.",
        )?;
        if current_target.roles.iter().any(|r| r.role == role) {
            return Err(ApiError::conflict(
                "role.exists",
                format!("node {node} already has role {role}"),
            ));
        }
        if let Some(other) = assigned_role_conflict(&role, &current_target.roles) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                format!("Role [{role}] conflicts with assigned role [{other}]."),
            ));
        }
        let source_status = current_source
            .roles
            .iter()
            .find(|r| r.role == role)
            .map(|r| r.status.as_str());
        if source_status != Some("active") {
            return Err(ApiError::validation(
                "role",
                format!(
                    "Role [{role}] cannot relocate from status [{}].",
                    source_status.unwrap_or("none")
                ),
            ));
        }
        let mut input = json!({"role": role, "from": source});
        match role.as_str() {
            "ingress" => {
                if state.serving_node.as_deref() == Some(&node) {
                    return Err(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "node.role_conflict",
                        "The serving Gateway cannot take the ingress role.",
                    ));
                }
                let route_ids = ingress_routes(&current_source, &current_target).await?;
                input["route_ids"] = json!(route_ids);
            }
            "websocket" => {
                let active = db::websockets::active_attached_instances().await?;
                if db::websockets::binding_change_running().await?
                    || active.iter().any(|&id| {
                        state
                            .locks
                            .held_by_other(&operations::instances::instance_key(id), None)
                    })
                {
                    return Err(relocation_busy());
                }
                if !active.is_empty() {
                    input["instance_ids"] = json!(active);
                }
            }
            _ => {}
        }
        db::set_role(&node, &role, "pending", chrono::Utc::now()).await?;
        Ok(operations::record(&node, relocate::KIND, input).await?)
    })
    .await?;
    let job = op.clone();
    operations::run(&state, op.clone(), move |s| relocate::job(s, job, claim));
    Ok(accepted(op))
}

fn relocation_busy() -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

async fn ingress_routes(source: &db::Node, target: &db::Node) -> ApiResult<Vec<i64>> {
    if db::routes::operation_running(&source.name, &target.name).await? {
        return Err(relocation_busy());
    }
    if db::routes::serves_public_route(&target.name).await? {
        return Err(ApiError::validation(
            "role",
            "The ingress destination cannot serve a public Route or run its target Instance.",
        ));
    }
    let mut moving = Vec::new();
    let mut staying = false;
    for route in db::routes::on_node(&source.name).await? {
        if route.status == "active" && route.publication == "public" {
            if route.instance_id.is_some()
                || !route.upstream.as_deref().is_some_and(remote_upstream)
            {
                return Err(ApiError::validation(
                    "role",
                    "An ingress Route must proxy to an upstream reachable from the destination Node.",
                ));
            }
            moving.push(route.id);
        } else {
            staying = true;
        }
    }
    if staying
        && !source.roles.iter().any(|r| {
            r.status == "active"
                && crate::api::routes::CADDY_ROLES.contains(&r.role.as_str())
                && r.role != "ingress"
        })
    {
        return Err(ApiError::conflict(
            "node.has_routes",
            "The source needs another active Caddy role to keep serving its other Routes.",
        ));
    }
    Ok(moving)
}

fn remote_upstream(upstream: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(upstream) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    if let Ok(ip) = ip {
        let ip = ip.to_canonical();
        return !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast();
    }
    host != "localhost" && !host.ends_with(".localhost")
}

#[cfg(test)]
#[path = "node_settings_tests.rs"]
mod handler_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wireguard_keys_must_be_canonical_32_byte_base64() {
        let key = STANDARD.encode([7u8; 32]);
        assert!(canonical_key(&key));
        assert!(!canonical_key(&STANDARD.encode([7u8; 31])));
        assert!(!canonical_key(&key.replace('=', "")));
        assert!(!canonical_key(&format!(" {key}")));
        assert!(!canonical_key("not base64"));
    }
}
