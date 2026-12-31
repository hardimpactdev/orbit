//! `node:update`, `node:settings`, and `node:role:relocate`.
//!
//! - `PATCH /nodes/{node}` with `name`, `platform` or `wireguard_public_key`. A name is what people and the private DNS call
//!   the node, and no more: everything else holds its identity, so a rename writes one column, and the agent keeps its
//!   sessions, credentials and work ([`crate::node_rename`]). [`check_rename`] says which node keeps its name. The WireGuard
//!   key is set only for an operator device: a Linux node's agent makes its own key. Setting
//!   `wireguard_ip` or `wireguard_public_key` needs Hub authority; a grant to the node is not enough.
//! - `dns_server_override` names the node's private resolver: the active `dns` holder's WireGuard address or its
//!   recorded `lan_ip`, never another address. `null` clears it back to the holder's WireGuard address. A change
//!   re-converges only that node's WireGuard peer; a `lan_ip` resolver must answer the node's check there, or the change
//!   is undone.
//! - `login_user` names the OS account the node's Remote Control Terminal runs as; `null` clears it. Only Hub authority
//!   sets it: a grant to the node is not enough.
//! - `settings.remote_control_terminal` turns that Terminal on for a Linux or macOS node ([`check_terminal`]).
//! - `POST /nodes/{node}/roles/{role}/relocate` with `force: true` and an optional `from`: moves `websocket`
//!   or `ingress` to `{node}` (Operation `node.role_relocate`, [`crate::operations::relocate`]). The Hub's role stays
//!   on its serving host: a request to move it is refused with `422 validation.failed`.
//!
//! Ported from Orbit's `UpdateNodeRequest`, `UpdateNodeAction::record`, `SetNodeWireGuardKeyRequest` and
//! `SetNodeWireGuardKeyAction`, `RelocateNodeRoleRequest` and `NodeRoleRelocateInput::prepare`. Left out with their
//! features: `reboot_hold`, `primary_agent`, `apps`, `nested_fleet`, `instance_host` and `ci`.

use std::{net::Ipv4Addr, time::Duration};

use axum::{Extension, Json, body::Bytes, extract::Path, http::StatusCode};
use laravel::{container::Inject, http::middleware::Timeout};
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult,
    nodes::{
        ViewContext, check_address_available, claim_node_operation, ensure_no_node_claim,
        ensure_no_running_node_operation, find_node, rex_url, valid_name, view,
    },
};
use crate::{
    AppState, access,
    db::{self, node_settings as sdb},
    node_rename::Renaming,
    operations::cluster_routes::RouteChanges,
    vpn::zone,
};

pub fn routes(route: &mut super::Api<'_>) {
    route
        .patch("node:update", "/nodes/{node}", update)
        .middleware(Timeout::after(access::REVOKE_ROUTE_TIMEOUT));
    route.patch("node:settings", "/nodes/{node}/settings", settings);
}

/// The platforms a node runs: Linux for a managed node, macOS, iOS, or iPadOS for an operator device.
pub const PLATFORMS: &[&str] = &["linux", "macos", "ios", "ipados"];

/// A JSON object body with only `allowed` keys, as Orbit's `TopLevelJsonObjectInspector` reads it. An empty body is
/// an empty object.
pub fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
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

pub fn string<'a>(map: &'a Map<String, Value>, key: &str) -> ApiResult<Option<&'a str>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be a string."),
        )),
    }
}

pub use orbit_hub_core::api::canonical_wireguard_key as canonical_key;

/// Known fields inside `PATCH /nodes/{node}` / `POST /nodes/{node}/roles` `settings`.
const SETTINGS_KEYS: &[&str] = &[
    "caddy_http_port",
    "caddy_https_port",
    "instance_project",
    "instance_pool",
    "zfs_parent_dataset",
    "zfs_arc_max",
    "release_pool_size",
    "varnish_port",
    "varnish_admin_port",
    "varnish_origin_port",
    "varnish_memory_mb",
    "varnish_ignore_cookies",
    "nested_fleet",
    "nested_fleet_source",
    "nested_memory_cap_gib",
    "max_concurrent_vms",
    "remote_control",
    "devices",
    "devices_allow_agents",
    TERMINAL_SWITCH,
    "task_instances",
    "task_priority",
    "task_slots",
];

/// The CPU architecture is fixed when the Hub enrolls a Linux node. Enrollment takes no Terminal: only a registered node
/// can serve one.
fn check_settings_keys(map: &Map<String, Value>, enrollment: bool) -> Result<(), String> {
    let allowed = SETTINGS_KEYS
        .iter()
        .copied()
        .filter(|name| !enrollment || *name != TERMINAL_SWITCH)
        .chain(enrollment.then_some("linux_architecture"));
    if let Some(key) = map
        .keys()
        .find(|k| !allowed.clone().any(|name| name == k.as_str()))
    {
        return Err(format!(
            "unknown setting {key}; settings are {}",
            allowed.collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(())
}

/// Reads the `settings` of a request that records a node. [`orbit_proto::RoleSettings`] itself skips a member it does not
/// know, since stored settings and orders may come from another release.
pub(super) fn request_settings<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<orbit_proto::RoleSettings, D::Error> {
    use serde::{Deserialize as _, de::Error as _};
    let map = Map::deserialize(deserializer)?;
    check_settings_keys(&map, true).map_err(D::Error::custom)?;
    serde_json::from_value(Value::Object(map)).map_err(D::Error::custom)
}

/// The switches of a macOS host. Each is off by default, only Hub authority changes one, and none needs another.
const MAC_SWITCHES: &[&str] = &["remote_control", "devices", "devices_allow_agents"];

/// The switch of a node's Remote Control Terminal. It is off by default, and only Hub authority changes it.
pub(super) const TERMINAL_SWITCH: &str = "remote_control_terminal";

/// The platforms that serve a Terminal.
pub(super) const TERMINAL_PLATFORMS: &[&str] = &["linux", "macos"];

/// Whether `body` changes Mac switches and nothing else. The Hub applies them itself, so such a change is saved while
/// an earlier one still converges: turning Simulators off never waits for an install.
fn only_mac_switches(body: &Map<String, Value>) -> bool {
    body.len() == 1
        && body
            .get("settings")
            .and_then(Value::as_object)
            .is_some_and(|s| {
                !s.is_empty() && s.keys().all(|key| MAC_SWITCHES.contains(&key.as_str()))
            })
}

fn opt_u32(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<u32>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Number(n)) => n
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(|v| Some(Some(v)))
            .ok_or_else(|| {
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

fn opt_u8(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<u8>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        // Any other integer is a value `RoleSettings::validate` refuses by name.
        Some(Value::Number(n)) => Ok(Some(Some(
            n.as_u64()
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or(u8::MAX),
        ))),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be an integer or null."),
        )),
    }
}

fn opt_u16_int(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<u16>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        // Any other number is mapped to u16::MAX so `RoleSettings::validate` refuses it by name.
        Some(Value::Number(n)) => Ok(Some(Some(
            n.as_u64()
                .and_then(|v| u16::try_from(v).ok())
                .unwrap_or(u16::MAX),
        ))),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be an integer or null."),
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

fn opt_bool(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<bool>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Bool(b)) => Ok(Some(Some(*b))),
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be a boolean or null."),
        )),
    }
}

pub(super) fn opt_string(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<String>>> {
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

fn opt_string_list(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<Vec<String>>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str() else {
                    return Err(ApiError::validation(
                        key,
                        format!("Every entry in {key} must be a string."),
                    ));
                };
                out.push(s.to_owned());
            }
            Ok(Some(Some(out)))
        }
        Some(_) => Err(ApiError::validation(
            key,
            format!("The {key} field must be an array of strings or null."),
        )),
    }
}

/// Whether updating a node's role settings changed `task_instances` or `task_slots`.
/// Any change (including opting out a replica, which can return a default node to unconfigured
/// fallback mode) can reopen Linux task admission, so all changes wake the Linux FIFO queue.
pub(super) fn linux_task_settings_changed(
    prev: &orbit_proto::RoleSettings,
    next: &orbit_proto::RoleSettings,
) -> bool {
    prev.task_instances != next.task_instances || prev.task_slots != next.task_slots
}

/// Validates and merges a JSON `settings` patch into `current.settings`.
///
/// Refuses changing `instance_project`, `instance_pool`, or `zfs_parent_dataset` while the node
/// already holds an `active`, `pending`, or `removing` `app-dev` role (`409 node.role_active`),
/// because changing the project, pool, or ZFS dataset underneath an active container host would
/// orphan existing containers.
pub(super) fn apply_settings_patch(
    current: &db::Node,
    effective_platform: &str,
    raw: &Value,
) -> ApiResult<orbit_proto::RoleSettings> {
    let Value::Object(map) = raw else {
        return Err(ApiError::validation(
            "settings",
            "The settings field must be a JSON object.",
        ));
    };
    check_settings_keys(map, false).map_err(|message| ApiError::validation("settings", message))?;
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
    if let Some(v) = opt_u64(map, "release_pool_size")? {
        next.release_pool_size = v;
    }
    if let Some(v) = opt_u16(map, "varnish_port")? {
        next.varnish_port = v;
    }
    if let Some(v) = opt_u16(map, "varnish_admin_port")? {
        next.varnish_admin_port = v;
    }
    if let Some(v) = opt_u16(map, "varnish_origin_port")? {
        next.varnish_origin_port = v;
    }
    if let Some(v) = opt_u32(map, "varnish_memory_mb")? {
        next.varnish_memory_mb = v;
    }
    if let Some(v) = opt_string_list(map, "varnish_ignore_cookies")? {
        next.varnish_ignore_cookies = v;
    }
    if let Some(v) = opt_bool(map, "nested_fleet")? {
        next.nested_fleet = v;
    }
    if let Some(v) = opt_string(map, "nested_fleet_source")? {
        next.nested_fleet_source = v;
    }
    if let Some(v) = opt_u32(map, "nested_memory_cap_gib")? {
        next.nested_memory_cap_gib = v;
    }
    if let Some(v) = opt_u8(map, "max_concurrent_vms")? {
        next.max_concurrent_vms = v;
    }
    if let Some(value) = map.get("task_priority") {
        next.task_priority = match value {
            Value::Null => None,
            _ => Some(
                value
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .ok_or_else(|| {
                        ApiError::validation("task_priority", "Expected an integer or null.")
                    })?,
            ),
        };
    }
    for (field, slot) in [
        ("remote_control", &mut next.remote_control),
        ("devices", &mut next.devices),
        ("devices_allow_agents", &mut next.devices_allow_agents),
    ] {
        let Some(v) = opt_bool(map, field)? else {
            continue;
        };
        if effective_platform != "macos" {
            return Err(ApiError::validation(
                field,
                format!("Only a macOS node takes {field}."),
            ));
        }
        // Keep an explicit off after clearing so the next converge can disable the host.
        *slot = Some(v.unwrap_or(false));
    }
    if let Some(v) = opt_bool(map, TERMINAL_SWITCH)? {
        if !TERMINAL_PLATFORMS.contains(&effective_platform) {
            return Err(ApiError::validation(
                TERMINAL_SWITCH,
                "Only a Linux or macOS node takes remote_control_terminal.",
            ));
        }
        next.remote_control_terminal = v;
    }
    if let Some(v) = opt_bool(map, "task_instances")? {
        next.task_instances = v;
    }
    if let Some(v) = opt_u16_int(map, "task_slots")? {
        next.task_slots = v;
    }
    if let Err(err) = next.validate() {
        return Err(ApiError::validation(err.field, err.message));
    }
    // Only a macOS node runs task VMs; clearing the setting is fine anywhere.
    if next.max_concurrent_vms.is_some()
        && next.max_concurrent_vms != current.settings.max_concurrent_vms
        && effective_platform != "macos"
    {
        return Err(ApiError::validation(
            "max_concurrent_vms",
            format!(
                "only a macOS node takes max_concurrent_vms; node {} runs {effective_platform}",
                current.name,
            ),
        ));
    }
    if map.get("task_instances").is_some_and(|v| !v.is_null())
        && !matches!(effective_platform, "linux" | "macos")
    {
        return Err(ApiError::validation(
            "task_instances",
            format!(
                "only a Linux or macOS node takes task_instances; node {} runs {effective_platform}",
                current.name,
            ),
        ));
    }
    if map.get("task_slots").is_some_and(|v| !v.is_null()) && effective_platform != "linux" {
        return Err(ApiError::validation(
            "task_slots",
            format!(
                "only a Linux node takes task_slots; node {} runs {effective_platform}",
                current.name,
            ),
        ));
    }
    let storage_changed = next.instance_project != current.settings.instance_project
        || next.instance_pool != current.settings.instance_pool
        || next.zfs_parent_dataset != current.settings.zfs_parent_dataset;
    let app_dev = current.roles.iter().any(|r| {
        r.role == "app-dev" && matches!(r.status.as_str(), "active" | "pending" | "removing")
    });
    // Turning nesting off underneath nested containers would leave a project Incus refuses to restrict; turning it on
    // only admits more.
    if app_dev && current.settings.hosts_nested_fleet() && !next.hosts_nested_fleet() {
        return Err(ApiError::conflict(
            "node.role_active",
            format!(
                "remove app-dev on node {} before turning nested_fleet off",
                current.name
            ),
        ));
    }
    if storage_changed && app_dev {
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

/// Check before revoking a changed identity and again in the transaction that saves the settings.
async fn changed_settings(
    node: &db::Node,
    platform: Option<&str>,
    patch: Option<&Value>,
) -> ApiResult<Option<orbit_proto::RoleSettings>> {
    let Some(raw) = patch else {
        return Ok(None);
    };
    let next = apply_settings_patch(node, platform.unwrap_or(&node.platform), raw)?;
    for (enabling, port, code, name) in [
        (
            next.remote_control == Some(true) && node.settings.remote_control != Some(true),
            orbit_proto::remote_control::HOST_PORT,
            "remote_control.port_in_use",
            "Remote Control",
        ),
        (
            next.offers_devices() && !node.settings.offers_devices(),
            orbit_proto::device_relay::PORT,
            "devices.port_in_use",
            "Simulators",
        ),
        (
            next.serves_terminal() && !node.settings.serves_terminal(),
            orbit_proto::remote_control::REMOTE_CONTROL_TERMINAL_PORT,
            "remote_control_terminal.port_in_use",
            "Terminal",
        ),
    ] {
        if enabling && db::conn::port_reserved(&node.name, port).await? {
            return Err(ApiError::conflict(
                code,
                format!(
                    "Port {port} is reserved on {}. Enable {name} after the reservation is released.",
                    node.name
                ),
            ));
        }
    }
    Ok((next != node.settings).then_some(next))
}

/// Whether `node` can serve the Terminal that `change` leaves it with. Turning it on takes an enrolled agent, and it needs
/// a login user and an IPv4 WireGuard address for as long as it is on. Checked before a changed identity is revoked and
/// again in the transaction that saves the change.
fn check_terminal(node: &db::Node, change: &TerminalChange<'_>) -> ApiResult<()> {
    let settings = change.settings.unwrap_or(&node.settings);
    // Another platform turns it off.
    if !settings.serves_terminal() || !TERMINAL_PLATFORMS.contains(&change.platform) {
        return Ok(());
    }
    if !node.settings.serves_terminal() && !(node.agent && node.nats_key.is_some()) {
        return Err(ApiError::validation(
            TERMINAL_SWITCH,
            format!(
                "Terminal needs Orbit Agent: enroll node {} first.",
                node.name
            ),
        ));
    }
    let login_user = match change.login_user {
        Some(user) => user.as_deref(),
        None => node.login_user.as_deref(),
    };
    if login_user.is_none() {
        return Err(ApiError::validation(
            "login_user",
            "Terminal runs as the node's login_user: set one, or turn remote_control_terminal off.",
        ));
    }
    let address = change.address.or(node.wireguard_ip.as_deref());
    if address.is_none_or(|ip| ip.parse::<Ipv4Addr>().is_err()) {
        return Err(ApiError::validation(
            "wireguard_ip",
            "Terminal listens on the node's IPv4 WireGuard address: set one, or turn remote_control_terminal off.",
        ));
    }
    Ok(())
}

/// What a request changes of the values [`check_terminal`] reads. `None` keeps the node's own.
struct TerminalChange<'a> {
    settings: Option<&'a orbit_proto::RoleSettings>,
    platform: &'a str,
    login_user: Option<&'a Option<String>>,
    address: Option<&'a str>,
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
            "dns_server_override",
            "login_user",
            "tags",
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
            "The request body must contain at least one of name, platform, lan_ip, wireguard_ip, wireguard_public_key, settings, dns_server_override, login_user, or tags.",
        ));
    }
    let requested_name = string(&body, "name")?;
    let mut names = vec![node.to_owned()];
    if let Some(new) = requested_name.filter(|name| *name != node) {
        names.push(new.to_owned());
    }
    let mac_switches = only_mac_switches(&body);
    let _claim = if requested_name.is_some() {
        // Only the node itself: the new name is nobody's yet, and `nodes` gives it to one node at most.
        Some(claim_node_operation(state, std::slice::from_ref(&names[0])).await?)
    } else {
        if !mac_switches {
            ensure_no_node_claim(state, &names).await?;
        }
        None
    };
    // Serialize all settings/identity PATCHes with each other, grants, and credentials on
    // `NodeAccess` without colliding with Shared `instance.create` work on `Node`.
    let _access_claim = state
        .locks
        .claim_revoking(names.iter().map(String::as_str))
        .await?;
    let current = find_node(node).await?;
    if !mac_switches {
        ensure_no_running_node_operation(node).await?;
    }
    // A value equal to the stored one is no change.
    let name = requested_name.filter(|n| *n != current.name);
    let platform = string(&body, "platform")?.filter(|p| *p != current.platform);
    // The name is what everybody finds the node by and its platform decides what enrollment admits (`nodes/whoami/enroll`
    // takes Linux and macOS peers), so only Hub authority changes either. A grant to the node is not enough.
    if name.is_some() || platform.is_some() {
        super::require_access(state, caller, &access::Scope::Hub).await?;
    }
    // A WireGuard key is the node's network identity. Like its address, only Hub authority sets it: whoever
    // holds the matching private key becomes the node.
    if body.contains_key("wireguard_public_key") {
        super::require_access(state, caller, &access::Scope::Hub).await?;
    }
    let key = string(&body, "wireguard_public_key")?
        .filter(|k| current.wireguard_public_key.as_deref() != Some(*k));
    let address = match string(&body, "wireguard_ip")? {
        Some(raw) => {
            super::require_access(state, caller, &access::Scope::Hub).await?;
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
            "The serving host's address is configured by the Hub.",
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
    let lan_ip = opt_string(&body, "lan_ip")?
        .filter(|raw| raw != &current.lan_ip)
        .map(|raw| crate::lan::validate(raw.as_deref()))
        .transpose()?;
    let resolver = match opt_string(&body, "dns_server_override")? {
        None => None,
        Some(raw) => {
            let next = raw.as_deref().map(parse_resolver).transpose()?;
            if next.map(|ip| ip.to_string()) != current.dns_server_override {
                super::require_access(state, caller, &access::Scope::Hub).await?;
                Some((next, check_resolver(state, &current, next).await?))
            } else {
                None
            }
        }
    };
    // The account decides what a Terminal on the node may do, so naming it takes more than a grant to the node.
    if body.contains_key("login_user") {
        super::require_access(state, caller, &access::Scope::Hub).await?;
    }
    let login_user = opt_string(&body, "login_user")?;
    if let Some(Some(user)) = &login_user
        && !orbit_proto::is_login_user(user)
    {
        return Err(ApiError::validation(
            "login_user",
            "The login_user field must be an OS user name other than root.",
        ));
    }
    // A grant holder cannot opt a screen, devices or a Terminal into use. Role addition already requires Hub authority.
    if body.get("settings").is_some_and(|patch| {
        let mut switches = MAC_SWITCHES.iter().chain([&TERMINAL_SWITCH]);
        switches.any(|key| patch.get(key).is_some())
    }) {
        super::require_access(state, caller, &access::Scope::Hub).await?;
    }
    let settings_patch = body.get("settings");
    let settings = changed_settings(&current, platform, settings_patch).await?;
    check_terminal(
        &current,
        &TerminalChange {
            settings: settings.as_ref(),
            platform: platform.unwrap_or(&current.platform),
            login_user: login_user.as_ref(),
            address: address.as_deref(),
        },
    )?;
    let tags = match body.get("tags") {
        None => None,
        Some(raw) => {
            let arr = raw.as_array().ok_or_else(|| {
                ApiError::validation("tags", "The tags field must be an array of strings.")
            })?;
            let mut parsed = Vec::with_capacity(arr.len());
            for item in arr {
                let tag = item.as_str().ok_or_else(|| {
                    ApiError::validation("tags", "Every entry in tags must be a string.")
                })?;
                parsed.push(tag.to_owned());
            }
            let normalized = orbit_hub_core::release_pipelines::validate_node_tags(&parsed)
                .map_err(|err| ApiError::validation("tags", err.to_string()))?;
            (normalized != current.tags).then_some(normalized)
        }
    };
    // The node answers in the private DNS under it, which has no name with a `_`.
    if let Some(n) = name
        && !(valid_name(n) && zone::valid_name(&zone::normalize(n)))
    {
        return Err(ApiError::validation(
            "name",
            "The name field must be 1 to 63 letters, digits or -, and begin and end with a letter or a digit.",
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
        check_rename(state, &current, new, address.as_deref()).await?;
        // The change of an address or a key ends the node's sessions first, which no refusal undoes. So look now whether the name
        // would be the node's in the zone, and take it all back.
        if address.is_some() || key.is_some() {
            let trial: ApiResult<()> = super::transaction(async || {
                if let Some(address) = &address {
                    check_address_available(&current.name, address).await?;
                    sdb::set_wireguard_address(&current.name, address).await?;
                }
                sdb::rename(current.id, new).await?;
                check_zone(state, new).await?;
                Err(ApiError::conflict(TRIAL, "Only a trial."))
            })
            .await;
            match trial {
                Err(error) if error.code == TRIAL => {}
                refused => refused?,
            }
        }
    }
    let caddy_ports_changed = settings.as_ref().is_some_and(|next| {
        next.caddy_http_port != current.settings.caddy_http_port
            || next.caddy_https_port != current.settings.caddy_https_port
    });
    // A repeated `lan_ip` or `wireguard_ip` retries the unfinished Cluster refresh of the addresses already committed;
    // a repeated `lan_ip` of the Router retries its unfinished LAN change.
    let pending_refresh = db::clusters::lan_refresh(&current.name).await?.is_some();
    let pending_router_change = db::clusters::router_lan_change_of(&current.name)
        .await?
        .is_some();
    let lan_retry = lan_ip.is_none()
        && body.contains_key("lan_ip")
        && (pending_refresh || pending_router_change);
    let wireguard_retry = address.is_none() && body.contains_key("wireguard_ip") && pending_refresh;
    let change = ClusterAddressChange {
        lan: lan_ip.is_some() || lan_retry,
        wireguard: address.is_some() || wireguard_retry,
        caddy_ports: caddy_ports_changed,
    };
    let member_cluster = db::clusters::for_member(&current.name).await?;
    let live = check_cluster_change(member_cluster.as_ref(), &current.name, change)?;
    if let Some(target) = live {
        check_lan_fallback(&current, lan_ip, address.as_deref()).await?;
        if target.router {
            check_router_lan_fallback(target.cluster, &current.name, lan_ip).await?;
        }
    }
    // Cluster routing and membership changes wait for the refresh, and it waits for theirs.
    let cluster_lock = match live {
        Some(target) => Some(lock_cluster(state, &current.name, target, change).await?),
        None => None,
    };
    let router_change = live.is_some_and(|target| target.router);
    let live = live.map(|target| target.cluster);
    if let Some(lan_ip) = lan_ip
        && let Some(previous) = current
            .lan_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        && lan_ip != Some(previous)
        && current.roles.iter().any(|r| r.role == "dns")
        && let Some(user) = sdb::nodes_resolving_at(previous).await?.first()
    {
        return Err(ApiError::conflict(
            "node.dns_server_override_in_use",
            format!(
                "Node {user} resolves private names at {previous}: clear its dns_server_override first."
            ),
        ));
    }
    if let Some(Some(ip)) = lan_ip
        && let Some(cluster) = &member_cluster
        && db::clusters::lan_ip_holder(cluster.id, &current.name, &ip.to_string())
            .await?
            .is_some()
    {
        return Err(ApiError::conflict(
            "cluster.lan_ip_conflict",
            "Another member of the Cluster has the same LAN address.",
        ));
    }
    // Probe the candidate LAN address from the active Cluster Router BEFORE committing the change.
    // When clearing `lan_ip` alongside a new `wireguard_ip`, probing waits until `refresh_member` has had the VPN hub
    // accept the new WireGuard address. On probe failure, refuse with the probe error and keep the previous address untouched.
    // The active Router's own LAN change is probed after it is saved: the host has often left the old network.
    let asked = chrono::Utc::now();
    let pre_probed = match (live, lan_ip) {
        (Some(id), Some(candidate))
            if !router_change && (candidate.is_some() || address.is_none()) =>
        {
            Some(
                crate::operations::clusters::probe_member_lan(state, id, &current.name, candidate)
                    .await
                    .map_err(probe_api_error)?,
            )
        }
        _ => None,
    };
    // The upstream the Router proxies the member's sites to before this change: an unfinished refresh keeps it for
    // live Router rebuilds until the Router has probed the new one.
    let applied_upstream = match live {
        Some(id) if !router_change => {
            crate::operations::clusters::applied_upstream(id, &current.name)
                .await
                .map_err(|error| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "cluster.store_failed",
                        error.message().to_owned(),
                    )
                })?
        }
        _ => None,
    };
    if address.is_some() || key.is_some() {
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
    let renamed = name.unwrap_or(&current.name).to_owned();
    let mut unchanged = name.is_none()
        && platform.is_none()
        && key.is_none()
        && settings.is_none()
        && address.is_none()
        && lan_ip.is_none()
        && resolver.is_none()
        && login_user
            .as_ref()
            .is_none_or(|user| *user == current.login_user)
        && tags.is_none();
    let mut committed_lan_ip_none =
        lan_ip.map_or_else(|| current.lan_ip.is_none(), |next| next.is_none());
    let mut mac_switched = false;
    let mut terminal_changed = false;
    let mut renaming = match name {
        Some(_) => Some(Renaming::begin(state).await),
        None => None,
    };
    let router_refresh = super::transaction(async || {
        let fresh = find_node(&current.name).await?;
        if requested_name.is_none() && !mac_switches {
            ensure_no_node_claim(state, &names).await?;
            ensure_no_running_node_operation(&fresh.name).await?;
        }
        if platform.is_some() {
            check_platform_change(&fresh)?;
        }
        if let Some(new) = name {
            // An Operation is recorded in a transaction too, under the node's name then: one that came before this is found here,
            // and one that comes after it does not find the node under its former name.
            check_rename(state, &fresh, new, address.as_deref()).await?;
        }
        if let Some(p) = platform {
            sdb::set_platform(&fresh.name, p).await?;
        }
        if let Some(k) = key {
            if db::vpn::peer_by_key(k).await?.is_some() {
                return Err(ApiError::conflict(
                    "node.wireguard_key_taken",
                    "This WireGuard key belongs to a staged peer.",
                ));
            }
            sdb::set_wireguard_key(&fresh.name, k).await?;
        }
        let mut fresh_settings = changed_settings(&fresh, platform, settings_patch).await?;
        // A later platform change back to macOS must not silently restore a screen or device grant.
        if platform.is_some_and(|p| p != "macos") && fresh.settings.configures_mac_host() {
            let next = fresh_settings.get_or_insert_with(|| fresh.settings.clone());
            next.remote_control = None;
            next.devices = None;
            next.devices_allow_agents = None;
        }
        // Nor may a change back bring a Terminal with it.
        if platform.is_some_and(|p| !TERMINAL_PLATFORMS.contains(&p))
            && fresh.settings.remote_control_terminal.is_some()
        {
            let next = fresh_settings.get_or_insert_with(|| fresh.settings.clone());
            next.remote_control_terminal = None;
        }
        check_terminal(
            &fresh,
            &TerminalChange {
                settings: fresh_settings.as_ref(),
                platform: platform.unwrap_or(&fresh.platform),
                login_user: login_user.as_ref(),
                address: address.as_deref(),
            },
        )?;
        let fresh_caddy_ports_changed = fresh_settings.as_ref().is_some_and(|next| {
            next.caddy_http_port != fresh.settings.caddy_http_port
                || next.caddy_https_port != fresh.settings.caddy_https_port
        });
        let fresh_change = ClusterAddressChange {
            caddy_ports: fresh_caddy_ports_changed,
            ..change
        };
        let fresh_cluster = db::clusters::for_member(&fresh.name).await?;
        let fresh_live = check_cluster_change(fresh_cluster.as_ref(), &fresh.name, fresh_change)?;
        if fresh_live.map(|target| target.cluster) != live
            || fresh_live.is_some_and(|target| target.router) != router_change
        {
            return Err(cluster_changed());
        }
        if let Some(id) = live {
            check_lan_fallback(&fresh, lan_ip, address.as_deref()).await?;
            if router_change {
                check_router_lan_fallback(id, &fresh.name, lan_ip).await?;
            }
        }
        let router_refresh = match live {
            Some(id) if router_change => {
                lan_ip.is_some()
                    || db::clusters::router_lan_change(id)
                        .await?
                        .is_some_and(|pending| pending.node == fresh.name)
            }
            Some(id) => needs_router_refresh(&fresh, id, lan_ip, address.is_some()).await?,
            None => false,
        };
        let fresh_login_user = login_user
            .as_ref()
            .filter(|user| **user != fresh.login_user);
        unchanged = name.is_none()
            && platform.is_none()
            && key.is_none()
            && fresh_settings.is_none()
            && address.is_none()
            && lan_ip.is_none()
            && fresh_login_user.is_none()
            && tags.is_none();
        terminal_changed = fresh_login_user.is_some()
            || fresh_settings
                .as_ref()
                .is_some_and(|next| next.serves_terminal() != fresh.settings.serves_terminal());
        if let Some(user) = fresh_login_user {
            sdb::set_login_user(&fresh.name, user.as_deref()).await?;
        }
        if let Some(next_tags) = &tags {
            sdb::set_tags(&fresh.name, next_tags).await?;
        }
        if let Some(next) = &fresh_settings {
            sdb::set_settings(&fresh.name, next).await?;
            mac_switched = next.remote_control != fresh.settings.remote_control
                || next.devices != fresh.settings.devices
                || next.devices_allow_agents != fresh.settings.devices_allow_agents;
            if fresh.platform == "macos"
                && (next.concurrent_vms() > fresh.settings.concurrent_vms()
                    || next.task_instances != fresh.settings.task_instances
                    || next.task_priority != fresh.settings.task_priority)
            {
                crate::extensions::vm_capacity_raised(&fresh.name).await?;
            }
            if fresh.platform == "linux" && linux_task_settings_changed(&fresh.settings, next) {
                crate::extensions::linux_task_capacity_changed().await?;
            }
        }
        if let Some(address) = &address {
            check_address_available(&current.name, address).await?;
            sdb::set_wireguard_address(&current.name, address).await?;
        }
        committed_lan_ip_none =
            lan_ip.map_or_else(|| fresh.lan_ip.is_none(), |next| next.is_none());
        if let Some(lan_ip) = lan_ip {
            if let Some(ip) = lan_ip
                && let Some(cluster) = db::clusters::for_member(&current.name).await?
                && db::clusters::lan_ip_holder(cluster.id, &current.name, &ip.to_string())
                    .await?
                    .is_some()
            {
                return Err(ApiError::conflict(
                    "cluster.lan_ip_conflict",
                    "Another member of the Cluster has the same LAN address.",
                ));
            }
            sdb::set_lan_ip(&current.name, lan_ip).await?;
        }
        if let Some(id) = live
            && router_refresh
            && router_change
        {
            // The Router stays selected: its LAN change is recorded beside, never as, a Router change.
            if let Some(next) = lan_ip {
                db::clusters::record_router_lan_change(
                    id,
                    &current.name,
                    fresh.lan_ip.as_deref(),
                    next.map(|ip| ip.to_string()).as_deref(),
                    chrono::Utc::now(),
                )
                .await?;
            }
        } else if let Some(id) = live
            && router_refresh
        {
            // A WireGuard address is never an obsolete source: the Router admits the whole WireGuard network. A
            // WireGuard-only change keeps the obsolete LAN sources and applied upstream of an unfinished refresh.
            let (previous, next) = match lan_ip {
                Some(next) => (fresh.lan_ip.clone(), next.map(|ip| ip.to_string())),
                None => (None, None),
            };
            db::clusters::record_lan_refresh(
                id,
                &current.name,
                previous.as_deref(),
                next.as_deref(),
                applied_upstream.as_deref(),
                chrono::Utc::now(),
            )
            .await?;
        }
        // Outside an active Router Cluster nothing admits an earlier address: a deactivated Cluster's Router was
        // withdrawn, and its next activation or Router change applies every member's address in full. A `lan_ip` or
        // `wireguard_ip` sent then, changed or the same, ends an unfinished refresh.
        if live.is_none() && (body.contains_key("lan_ip") || body.contains_key("wireguard_ip")) {
            db::clusters::finish_lan_refresh(&current.name).await?;
            db::clusters::finish_router_lan_change_of(&current.name).await?;
        }
        if let Some((next, _)) = resolver {
            sdb::set_dns_server_override(&current.name, next).await?;
        }
        if let (Some(new), Some(renaming)) = (name, renaming.take()) {
            renaming.rename(current.id, new).await?;
            // Only the zone with the new name says whose it is there: Routes, Clusters and roles have names of their own.
            check_zone(state, new).await?;
            // The private DNS has the name too. This goes with the commit: a repeat of the request would find nothing to do.
            let state = state.clone();
            laravel::db::after_commit(move || async move {
                crate::vpn::refresh(&state).await;
                Ok(())
            })
            .await?;
        }
        Ok(router_refresh)
    })
    .await;
    // Not taken when the transaction ended before the rename.
    drop(renaming);
    let router_refresh = router_refresh?;
    if !unchanged {
        crate::extensions::firewall_changed(renamed.clone());
    }
    // A Mac serves its devices at its WireGuard address: a new one is as much a change as a switch.
    if (mac_switched || address.is_some())
        && let Some(reconcile) = state.hooks.reconcile_mac
    {
        reconcile(state.clone(), renamed.clone());
    }
    if address.is_some() {
        // The node listens on it, and every node it holds a grant to admits it there.
        state.reconcile_terminals(None);
    } else if terminal_changed {
        state.reconcile_terminals(Some(&renamed));
    }
    if address.is_some() || key.is_some() {
        crate::bus_link::reidentified(state, &current.name).await;
    }
    // The `dns` holder's `lan_ip` is a listen address of the private DNS: a change or a clear republishes it.
    let dns_lan_changed = lan_ip.is_some()
        && current
            .roles
            .iter()
            .any(|r| r.role == "dns" && r.status == "active");
    let cluster_lan_changed =
        member_cluster.is_some() && (lan_ip.is_some() || lan_retry || caddy_ports_changed);
    if member_cluster.is_some() && (lan_ip.is_some() || lan_retry) && committed_lan_ip_none {
        crate::vpn::sync_cluster_lan_firewall_for(state, &renamed).await;
    }
    // A repeated `wireguard_ip` whose refresh is unfinished resends the peers too: an earlier hub update may have
    // failed.
    if key.is_some() || address.is_some() || dns_lan_changed || wireguard_retry {
        crate::vpn::refresh(state).await;
    } else if cluster_lan_changed {
        crate::vpn::refresh_peers(state).await;
    }
    let resolver_converge = match resolver {
        Some((next, proof)) => {
            Some(converge_resolver(state, &current, &renamed, next, proof).await?)
        }
        None => None,
    };
    // The addresses are committed: the Cluster converges on them while it stays active. A failure leaves the change
    // recorded, and repeating the same request retries the refresh. A WireGuard-only change that leaves the Router's
    // upstream as it was needs no Router refresh.
    let cluster_refresh = match (live, cluster_lock) {
        (Some(id), Some(lock)) if router_refresh && router_change => Some(
            lock.follow(|| crate::operations::clusters::refresh_router_lan(state, id, &renamed))
                .await
                .map_err(|error| {
                    ApiError::new(
                        StatusCode::BAD_GATEWAY,
                        "cluster.member_refresh_failed",
                        format!(
                            "Node {renamed}'s LAN address is saved, but its Cluster did not converge on the Router's new address: {}. Repeat the same request to retry.",
                            error.message()
                        ),
                    )
                })?,
        ),
        (Some(id), Some(lock)) if router_refresh => Some(
            lock.follow(|| crate::operations::clusters::refresh_member(state, id, &renamed, (pre_probed, asked)))
                .await
                .map_err(|error| {
                    ApiError::new(
                        StatusCode::BAD_GATEWAY,
                        "cluster.member_refresh_failed",
                        format!(
                            "Node {renamed}'s addresses are saved, but its Cluster did not converge on them: {}. Repeat the same request to retry.",
                            error.message()
                        ),
                    )
                })?,
        ),
        _ => None,
    };
    let n = find_node(&renamed).await?;
    let tools = db::tools::list(&n.name).await?;
    let runtimes = orbit_hub_core::converge::runtimes_digest(&n).await?;
    let conn = db::conn::node_env_summary(&n.name).await?;
    let fleet_root_ca = crate::db::pki::root_certificate().await?;
    let task_slots_used = db::instances::awake_linux_task_slots(&n.name).await?;
    let rex_url = rex_url(state, caller, &n).await?;
    let mut reply = json!({
        "data": view(
            state,
            n,
            ViewContext {
                tools: &tools,
                runtimes,
                conn: conn.as_ref(),
                detail: false,
                fleet_root_ca: fleet_root_ca.as_deref(),
                approval: &db::provider_approval::load().await?,
                task_slots_used,
                default_resolver: crate::vpn::default_resolver().await?,
                hub_destination: crate::vpn::hub_destination(state).await?,
                rex_url,
            },
        )
    });
    let mut meta = Map::new();
    if unchanged {
        // Orbit's `UpdateNodeResult::Unchanged`: nothing was written.
        meta.insert("skipped".into(), json!("node.unchanged"));
    }
    if let Some(outcome) = resolver_converge {
        meta.insert("dns_server_converge".into(), outcome);
    }
    if let Some(outcome) = cluster_refresh {
        meta.insert("cluster_refresh".into(), outcome);
    }
    if !meta.is_empty() {
        reply["meta"] = Value::Object(meta);
    }
    Ok(Json(reply))
}

/// The active Router Cluster that converges on a node's address change while it stays active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveChange {
    cluster: i64,
    /// The node is the Cluster's active Router: its LAN change runs as a same-node cutover.
    router: bool,
}

/// The address and port parts of a node change that a Cluster's routing depends on.
#[derive(Debug, Clone, Copy, Default)]
struct ClusterAddressChange {
    lan: bool,
    wireguard: bool,
    caddy_ports: bool,
}

fn router_change_required(message: impl Into<String>) -> ApiError {
    ApiError::conflict("cluster.router_change_required", message)
}

fn probe_api_error(error: crate::operations::JobError) -> ApiError {
    let code = match error.code() {
        "route.probe_failed" => "route.probe_failed",
        "route.target_invalid" => "route.target_invalid",
        "cluster.router_change_required" => "cluster.router_change_required",
        "cluster.router_node_invalid" => "cluster.router_node_invalid",
        "pki.no_caddy" => "pki.no_caddy",
        "node.unreachable" | "node.offline" => "node.unreachable",
        _ => "route.probe_failed",
    };
    let status = match code {
        "cluster.router_change_required"
        | "cluster.router_node_invalid"
        | "route.target_invalid"
        | "node.unreachable" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_GATEWAY,
    };
    ApiError::new(status, code, error.message().to_owned())
}

fn cluster_changed() -> ApiError {
    ApiError::conflict(
        "cluster.router_busy",
        "The Cluster's routing or membership changed during the request. Retry it.",
    )
}

/// Decides whether a member's address change is allowed. Answers the Cluster that must converge on it while it stays
/// active: a LAN or WireGuard address change of a member other than the Router of an active Cluster in Router mode,
/// or a LAN change of its active Router. The same check runs before the transaction, under the Cluster lock, and
/// inside the transaction.
///
/// Refused with `409 cluster.router_change_required`: any change while a Router change is unfinished; any change in an
/// active Cluster in direct mode; a Caddy port change in an active Cluster with a Router, also alongside an address
/// change; and a WireGuard address change of the active Router, also alongside a LAN change.
fn check_cluster_change(
    cluster: Option<&db::clusters::Cluster>,
    node: &str,
    change: ClusterAddressChange,
) -> ApiResult<Option<LiveChange>> {
    use db::clusters::{Mode, State};
    let Some(cluster) = cluster else {
        return Ok(None);
    };
    if !(change.lan || change.wireguard || change.caddy_ports) {
        return Ok(None);
    }
    if cluster.retiring_router.is_some()
        || !matches!(cluster.router_status.as_deref(), None | Some("active"))
    {
        return Err(router_change_required(
            "Finish the Cluster's Router change before changing a member's addresses or Caddy ports.",
        ));
    }
    if cluster.state != State::Active {
        return Ok(None);
    }
    if cluster.mode == Mode::Direct {
        return Err(router_change_required(
            "The Cluster serves its private names directly: deactivate it before changing a member's addresses or Caddy ports.",
        ));
    }
    if !cluster.has_router() {
        return Ok(None);
    }
    if change.caddy_ports {
        return Err(router_change_required(
            "Deactivate the Cluster and finish its Router changes before changing a member's Caddy ports.",
        ));
    }
    let router = cluster.router.as_deref() == Some(node);
    if router && change.wireguard {
        return Err(router_change_required(format!(
            "Node {node} is the Cluster's active Router: moving its WireGuard address needs a Router change."
        )));
    }
    Ok(Some(LiveChange {
        cluster: cluster.id,
        router,
    }))
}

/// A Router without a LAN address reaches every remote Route owner at its WireGuard address: clearing the active
/// Router's `lan_ip` needs one on each.
async fn check_router_lan_fallback(
    id: i64,
    router: &str,
    lan_ip: Option<Option<Ipv4Addr>>,
) -> ApiResult<()> {
    if lan_ip != Some(None) {
        return Ok(());
    }
    for owner in db::clusters::private_route_owners(id).await? {
        if owner == router {
            continue;
        }
        let reachable = db::get_node(&owner).await?.is_some_and(|node| {
            node.wireguard_ip
                .as_deref()
                .is_some_and(|ip| ip.parse::<Ipv4Addr>().is_ok())
        });
        if !reachable {
            return Err(ApiError::conflict(
                "cluster.lan_ip_required",
                format!(
                    "Node {owner} serves private Routes through the Cluster Router and has no WireGuard address the Router could reach without its LAN address: keep the Router's lan_ip."
                ),
            ));
        }
    }
    Ok(())
}

/// A Route owner whose LAN address is cleared falls back to its WireGuard address as the Router's upstream: the one
/// `wireguard_ip` sets in the same request, else its current one.
async fn check_lan_fallback(
    node: &db::Node,
    lan_ip: Option<Option<Ipv4Addr>>,
    wireguard_ip: Option<&str>,
) -> ApiResult<()> {
    if lan_ip == Some(None)
        && wireguard_ip
            .or(node.wireguard_ip.as_deref())
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .is_none()
        && db::clusters::owns_private_routes(&node.name).await?
    {
        return Err(ApiError::conflict(
            "cluster.lan_ip_required",
            format!(
                "Node {} serves private Routes through the Cluster Router and has no WireGuard address to fall back to: keep its LAN address.",
                node.name
            ),
        ));
    }
    Ok(())
}

/// Whether the live Cluster `id` must refresh its Router for the member's change: any LAN change, any unfinished
/// refresh, and a WireGuard change that moves the Router's upstream, which is the WireGuard address only for a Route
/// owner without a LAN address. `node` is the member's record before the change.
async fn needs_router_refresh(
    node: &db::Node,
    id: i64,
    lan_ip: Option<Option<Ipv4Addr>>,
    wireguard_changed: bool,
) -> ApiResult<bool> {
    if lan_ip.is_some()
        || db::clusters::lan_refresh(&node.name)
            .await?
            .is_some_and(|pending| pending.cluster_id == id)
    {
        return Ok(true);
    }
    // A Router without a LAN address reaches every member at its WireGuard address.
    let router_lan = match db::clusters::get(id).await?.and_then(|c| c.router) {
        Some(router) => db::get_node(&router).await?.and_then(|r| r.lan_ip),
        None => None,
    };
    Ok(wireguard_changed
        && (node.lan_ip.is_none() || router_lan.is_none())
        && db::clusters::owns_private_routes(&node.name).await?)
}

/// Holds the Cluster as Route publication and Router changes do, then checks again under the lock: an Operation
/// admitted before it may still run, and the membership or routing may have changed.
async fn lock_cluster<'a>(
    state: &'a AppState,
    node: &'a str,
    target: LiveChange,
    change: ClusterAddressChange,
) -> ApiResult<RouteChanges<'a>> {
    let id = target.cluster;
    let lock = RouteChanges::lock(state, [node])
        .await
        .map_err(|error| ApiError::conflict("cluster.router_busy", error.message().to_owned()))?;
    let cluster = db::clusters::for_member(node).await?;
    if cluster.as_ref().and_then(|c| c.active_router()).is_none()
        || check_cluster_change(cluster.as_ref(), node, change)? != Some(target)
    {
        return Err(cluster_changed());
    }
    if db::clusters::router_busy(id).await? || db::clusters::membership_busy(node).await? {
        return Err(ApiError::conflict(
            "cluster.router_busy",
            "Another change is running on the Cluster.",
        ));
    }
    Ok(lock)
}

fn parse_resolver(raw: &str) -> ApiResult<Ipv4Addr> {
    let ip = raw.parse::<Ipv4Addr>().map_err(|_| {
        ApiError::validation("dns_server_override", "Enter an IPv4 address or null.")
    })?;
    if !(ip.is_private()
        || access::WireGuardNetwork::configured()
            .address(raw)
            .is_some())
    {
        return Err(ApiError::validation(
            "dns_server_override",
            "Enter a private address: the dns node's WireGuard address or LAN address.",
        ));
    }
    Ok(ip)
}

/// Refuses a resolver change before anything is written: the `dns` holder must be one node, a set resolver must be
/// one of its addresses, and only a managed Linux peer, the node the Hub converges, takes one. A `lan_ip` resolver
/// is proven from the node itself, so that node must be online. Answers whether the change needs that proof.
async fn check_resolver(
    state: &AppState,
    node: &db::Node,
    next: Option<Ipv4Addr>,
) -> ApiResult<bool> {
    let owner = db::vpn::active_dns_owner()
        .await?
        .map_err(|error| ApiError::conflict(error.code(), error.message()))?;
    let Some(ip) = next else {
        return Ok(false);
    };
    if !owner.serves(ip) {
        return Err(ApiError::validation(
            "dns_server_override",
            format!(
                "Enter the WireGuard address or LAN address of the dns node {}.",
                owner.node
            ),
        ));
    }
    if !node.agent
        || node.platform != "linux"
        || state.is_serving_node(&node.name)
        || node
            .roles
            .iter()
            .any(|r| r.role == "vpn" || r.role == "dns")
    {
        return Err(ApiError::conflict(
            "node.dns_server_override_unmanaged",
            format!(
                "Node {} is not a managed Linux VPN peer: the Hub does not set its resolver.",
                node.name
            ),
        ));
    }
    let proof = Some(ip) != owner.wireguard_ip;
    if proof && !state.presence.is_online(&node.name) {
        return Err(ApiError::conflict(
            "node.offline",
            format!(
                "Node {} must be online to prove it reaches the dns node at {ip}.",
                node.name
            ),
        ));
    }
    Ok(proof)
}

/// How long a `lan_ip` resolver has to prove itself on the node, well inside the route's own limit
/// ([`access::REVOKE_ROUTE_TIMEOUT`]) so the caller hears the outcome and a dropped request never decides it.
#[cfg(not(test))]
const RESOLVER_PROOF_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(test)]
const RESOLVER_PROOF_TIMEOUT: Duration = Duration::from_millis(500);

/// Sends the node its new resolver. The send, the proof and any rollback run in a task of their own, so a caller that
/// gives up, or a request the route's limit drops, never leaves an unproven resolver behind.
///
/// A `lan_ip` resolver (`proof`) counts only when the node applied it and its check resolved the `dns` node's name
/// there within [`RESOLVER_PROOF_TIMEOUT`]. Otherwise the previous resolver is written back at once, unless a later
/// change replaced it, and the change is refused; the node gets its previous resolver once the order already sent has
/// finished, so the restore always comes after it. Any other change stays written, and a node that missed it gets it
/// at its next converge.
async fn converge_resolver(
    state: &AppState,
    current: &db::Node,
    node: &str,
    next: Option<Ipv4Addr>,
    proof: bool,
) -> ApiResult<Value> {
    let previous = current
        .dns_server_override
        .as_deref()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok());
    let (state, node) = (state.clone(), node.to_owned());
    let converge = laravel::task::spawn({
        let (state, node) = (state.clone(), node.clone());
        async move { crate::vpn::converge_resolver(&state, &node).await }
    });
    let decided = laravel::task::spawn(async move {
        if !proof {
            return Ok(
                match tokio::time::timeout(RESOLVER_PROOF_TIMEOUT, converge).await {
                    Ok(Ok(Ok(out))) => out,
                    Ok(Ok(Err(e))) => json!({"error": e.message()}),
                    Ok(Err(e)) => json!({"error": e.to_string()}),
                    Err(_) => {
                        json!({"pending": "The node has not answered yet; it gets the resolver when it does or at its next converge."})
                    }
                },
            );
        }
        let mut converge = converge;
        let mut in_flight = false;
        let failure = match tokio::time::timeout(RESOLVER_PROOF_TIMEOUT, &mut converge).await {
            Ok(Ok(Ok(out))) if out.get("skipped").is_none() && out["dns"]["checked"] == true => {
                return Ok(out);
            }
            Ok(Ok(Ok(out))) => format!(
                "the node did not apply it ({})",
                out.get("skipped").unwrap_or(&Value::Null)
            ),
            Ok(Ok(Err(e))) => e.message().to_owned(),
            Ok(Err(e)) => e.to_string(),
            Err(_) => {
                in_flight = true;
                format!(
                    "the node gave no proof within {} seconds",
                    RESOLVER_PROOF_TIMEOUT.as_secs_f32()
                )
            }
        };
        if sdb::restore_dns_server_override(&node, next, previous).await? {
            let (state, node) = (state.clone(), node.clone());
            laravel::task::spawn(async move {
                // The order in flight holds the node's peer claim until it finishes; the restore follows it.
                if in_flight {
                    let _ = converge.await;
                }
                if let Err(error) = crate::vpn::converge_resolver(&state, &node).await {
                    tracing::warn!(%node, error = %error.message(), "restoring the node's previous resolver failed");
                }
            });
        }
        Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "node.dns_server_override_unreachable",
            format!(
                "Node {node} could not resolve private names at its new resolver, which was undone: {failure}"
            ),
        ))
    });
    decided.await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            format!("the resolver change task failed: {e}"),
        )
    })?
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

/// How a rename that is only tried ends.
const TRIAL: &str = "node.rename_trial";

/// Refuses the name `new`, which its node has within this transaction, when the private DNS would answer somebody else for it, or
/// could not have it.
async fn check_zone(state: &AppState, new: &str) -> ApiResult<()> {
    let Some(settings) = db::vpn::settings().await? else {
        return Ok(());
    };
    if !zone::valid_name(&zone::normalize(&format!("{new}.{}", settings.domain))) {
        return Err(ApiError::validation(
            "name",
            format!(
                "The private DNS cannot have the name {new}.{}.",
                settings.domain
            ),
        ));
    }
    let node = find_node(new).await?;
    let address = node.wireguard_ip.as_deref().and_then(|ip| ip.parse().ok());
    if let Some(name) = crate::vpn::foreign_name(state, new, address).await? {
        return Err(name_conflict(
            new,
            &format!("the private DNS answers {name} for something else"),
        ));
    }
    Ok(())
}

fn name_conflict(new: &str, why: &str) -> ApiError {
    ApiError::conflict(
        "node.name_conflict",
        format!("The name [{new}] is not free: {why}."),
    )
}

/// Refuses the name `new` for `node`, which has the WireGuard address `address` after this request or else keeps its own.
async fn check_rename(
    state: &AppState,
    node: &db::Node,
    new: &str,
    address: Option<&str>,
) -> ApiResult<()> {
    let name = &node.name;
    if state.is_serving_node(name) {
        return Err(ApiError::conflict(
            "node.serving_host",
            "The Hub's serving host cannot be renamed.",
        ));
    }
    if db::hub_rename::is_vpn_hub(name).await? {
        return Err(ApiError::conflict(
            "node.vpn_hub",
            format!("Node {name} is the WireGuard hub and keeps its name."),
        ));
    }
    if db::node_removal::claimed(name).await? {
        return Err(ApiError::conflict(
            "node.removing",
            format!("Node {name} is being removed."),
        ));
    }
    let wire = db::node_wire::of_id(node.id).await?;
    if wire.is_some_and(|wire| wire.legacy.is_some()) {
        return Err(ApiError::conflict(
            "node.identity_not_migrated",
            format!(
                "The agent on node {name} still connects by a name. Update it and wait until it moved to the node's identity."
            ),
        ));
    }
    if db::node_ids::taken(new, node.id).await? {
        return Err(ApiError::validation(
            "name",
            format!("The name [{new}] is already registered."),
        ));
    }
    if db::hub_rename::reserves(new).await? {
        return Err(ApiError::conflict(
            db::hub_rename::NAME_RESERVED,
            db::hub_rename::NAME_RESERVED_MESSAGE,
        ));
    }
    if db::hub_rename::is_hub_name(new) {
        return Err(ApiError::conflict(
            db::hub_rename::NAME_RESERVED,
            "This name is reserved for the Hub's own node.",
        ));
    }
    // The private DNS answers for the node's name and everything below it.
    let domain = db::vpn::settings().await?.map(|vpn| vpn.domain);
    let below: Vec<String> = [
        Some(format!("*.{new}")),
        domain.map(|domain| format!("*.{new}.{domain}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let below: Vec<&str> = below.iter().map(String::as_str).collect();
    let address = address.or(node.wireguard_ip.as_deref());
    let claims = db::hub_rename::name_claims(new, &below, address).await?;
    if !claims.is_empty() {
        return Err(name_conflict(new, &claims.join(", ")));
    }
    // A job that waits or runs knows its nodes by the names they had when it began, with or without a Node lock.
    if !db::hub_rename::open_operations(name).await?.is_empty() {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "Another Operation owns this target.",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "node_settings_tests.rs"]
mod handler_tests;

#[cfg(test)]
mod tests {
    use super::{ClusterAddressChange, LiveChange, canonical_key, check_cluster_change};
    use crate::db::clusters::{Cluster, Mode, State};
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    fn cluster(state: State, mode: Mode, router: Option<&str>, status: Option<&str>) -> Cluster {
        let now = chrono::Utc::now();
        Cluster {
            id: 7,
            name: "dev".into(),
            tld: Some("test".into()),
            state,
            mode,
            router: router.map(Into::into),
            router_status: status.map(Into::into),
            retiring_router: None,
            nodes: vec!["beast".into(), "studio".into()],
            created_at: now,
            updated_at: now,
        }
    }

    const LAN: ClusterAddressChange = ClusterAddressChange {
        lan: true,
        wireguard: false,
        caddy_ports: false,
    };

    fn code(result: crate::api::ApiResult<Option<LiveChange>>) -> String {
        result.unwrap_err().code.to_owned()
    }

    const WIREGUARD: ClusterAddressChange = ClusterAddressChange {
        lan: false,
        wireguard: true,
        caddy_ports: false,
    };

    #[test]
    fn only_an_address_change_of_a_non_router_member_of_an_active_router_cluster_runs_live() {
        let routed = cluster(State::Active, Mode::Router, Some("beast"), Some("active"));
        for change in [
            LAN,
            WIREGUARD,
            ClusterAddressChange {
                wireguard: true,
                ..LAN
            },
        ] {
            assert_eq!(
                check_cluster_change(Some(&routed), "studio", change).unwrap(),
                Some(LiveChange {
                    cluster: 7,
                    router: false
                })
            );
        }
        // The active Router's LAN change runs live as a same-node cutover.
        assert_eq!(
            check_cluster_change(Some(&routed), "beast", LAN).unwrap(),
            Some(LiveChange {
                cluster: 7,
                router: true
            })
        );
        // No change, no Cluster, an inactive Cluster or an active one without a Router: nothing to converge.
        let none = ClusterAddressChange::default();
        assert_eq!(
            check_cluster_change(Some(&routed), "studio", none).unwrap(),
            None
        );
        assert_eq!(check_cluster_change(None, "studio", LAN).unwrap(), None);
        let inactive = cluster(State::Inactive, Mode::Router, Some("beast"), Some("active"));
        let ports = ClusterAddressChange {
            caddy_ports: true,
            ..LAN
        };
        assert_eq!(
            check_cluster_change(Some(&inactive), "studio", ports).unwrap(),
            None
        );
        let bare = cluster(State::Active, Mode::Router, None, None);
        assert_eq!(
            check_cluster_change(Some(&bare), "studio", LAN).unwrap(),
            None
        );
    }

    #[test]
    fn router_moves_transitions_direct_mode_and_mixed_changes_are_refused() {
        let required = "cluster.router_change_required";
        let routed = cluster(State::Active, Mode::Router, Some("beast"), Some("active"));
        // The active Router's WireGuard address, also beside a LAN change, and its Caddy ports.
        for change in [
            WIREGUARD,
            ClusterAddressChange {
                caddy_ports: true,
                ..LAN
            },
            ClusterAddressChange {
                wireguard: true,
                ..LAN
            },
        ] {
            assert_eq!(
                code(check_cluster_change(Some(&routed), "beast", change)),
                required
            );
        }
        for change in [
            ClusterAddressChange {
                caddy_ports: true,
                ..LAN
            },
            ClusterAddressChange {
                caddy_ports: true,
                ..WIREGUARD
            },
            ClusterAddressChange {
                lan: false,
                caddy_ports: true,
                wireguard: false,
            },
        ] {
            assert_eq!(
                code(check_cluster_change(Some(&routed), "studio", change)),
                required
            );
        }
        let direct = cluster(State::Active, Mode::Direct, None, None);
        for change in [LAN, WIREGUARD] {
            assert_eq!(
                code(check_cluster_change(Some(&direct), "studio", change)),
                required
            );
        }
        // A Router recorded beside direct mode never runs a live Router LAN change.
        let direct_router = cluster(State::Active, Mode::Direct, Some("beast"), Some("active"));
        assert_eq!(
            code(check_cluster_change(Some(&direct_router), "beast", LAN)),
            required
        );
        for status in ["staging", "activating", "deactivating", "withdrawing"] {
            let moving = cluster(State::Active, Mode::Router, Some("beast"), Some(status));
            for change in [LAN, WIREGUARD] {
                for node in ["studio", "beast"] {
                    assert_eq!(
                        code(check_cluster_change(Some(&moving), node, change)),
                        required
                    );
                }
            }
            let moving = cluster(State::Inactive, Mode::Router, Some("beast"), Some(status));
            assert_eq!(
                code(check_cluster_change(Some(&moving), "studio", LAN)),
                required
            );
        }
        let mut retiring = routed.clone();
        retiring.retiring_router = Some("shark".into());
        for node in ["studio", "beast"] {
            assert_eq!(
                code(check_cluster_change(Some(&retiring), node, LAN)),
                required
            );
        }
    }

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
