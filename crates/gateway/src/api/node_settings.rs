//! `node:update` (with what Orbit's `node:settings` held) and `node:role:relocate`.
//!
//! - `PATCH /nodes/{node}` with `name`, `platform`, `wireguard_public_key`, `lan_ip` or `wireguard_ip`. A node's name is its agent's NATS identity
//!   (subjects, consumer, permissions), so only a node whose agent never connected (an operator device) is renamed. The
//!   WireGuard key is set only for an operator device: a Linux node's agent makes its own key.
//! - `POST /nodes/{node}/roles/{role}/relocate` with `force: true` and an optional `from`: moves `gateway` or
//!   `websocket` to `{node}` (Operation `node.role_relocate`, [`crate::operations::relocate`]).
//!
//! Ported from Orbit's `UpdateNodeRequest`, `UpdateNodeAction::record`, `SetNodeWireGuardKeyRequest` and
//! `SetNodeWireGuardKeyAction`, `RelocateNodeRoleRequest` and `NodeRoleRelocateInput::prepare`. Left out with their
//! features: `reboot_hold`, `primary_agent`, `apps`, `nested_fleet`, `instance_host` and `ci`.

use axum::{Json, body::Bytes, extract::Path, response::Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{container::Inject, routing::Router};
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, accepted,
    nodes::{check_role, claim, find_node, valid_name, view},
};
use crate::{
    AppState,
    db::{self, node_settings as sdb},
    operations::{self, relocate},
};

pub fn routes(route: &mut Router) {
    route.patch("/nodes/{node}", update);
    route.post("/nodes/{node}/roles/{role}/relocate", relocate);
}

/// The platforms a node runs: Linux for a managed node, macOS or iPadOS for an operator device.
pub const PLATFORMS: &[&str] = &["linux", "macos", "ipados"];

/// A JSON object body with only `allowed` keys, as Orbit's `TopLevelJsonObjectInspector` reads it. An empty body is
/// an empty object.
fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let Value::Object(map) =
        serde_json::from_slice(body).map_err(|e| ApiError::validation(format!("body: {e}")))?
    else {
        return Err(ApiError::validation("body: must be a JSON object"));
    };
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(ApiError::validation(format!(
            "body: unknown field {key}; fields are {}",
            allowed.join(", ")
        )));
    }
    Ok(map)
}

fn string<'a>(map: &'a Map<String, Value>, key: &str) -> ApiResult<Option<&'a str>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::validation(format!(
            "The {key} field must be a string."
        ))),
    }
}

/// An IPv4 address field: `Some(None)` clears it (null or an empty string), as Orbit's `--lan-ip=`.
fn address(map: &Map<String, Value>, key: &str) -> ApiResult<Option<Option<String>>> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.is_empty() => Ok(Some(None)),
        Some(Value::String(s)) if s.parse::<std::net::Ipv4Addr>().is_ok() => {
            Ok(Some(Some(s.clone())))
        }
        Some(_) => Err(ApiError::validation(format!(
            "The {key} field must be an IPv4 address, or empty to clear it."
        ))),
    }
}

/// A WireGuard public key: canonical base64 of exactly 32 bytes.
pub fn canonical_key(key: &str) -> bool {
    STANDARD
        .decode(key)
        .is_ok_and(|bytes| bytes.len() == 32 && STANDARD.encode(&bytes) == key)
}

async fn update(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let current = find_node(&node).await?;
    let body = object(
        &body,
        &[
            "name",
            "platform",
            "wireguard_public_key",
            "lan_ip",
            "wireguard_ip",
        ],
    )?;
    if body.is_empty() {
        return Err(ApiError::validation(
            "The request body must contain at least one of name, platform, wireguard_public_key, lan_ip, or wireguard_ip.",
        ));
    }
    // A value equal to the stored one is no change.
    let name = string(&body, "name")?.filter(|n| *n != current.name);
    let platform = string(&body, "platform")?.filter(|p| *p != current.platform);
    let key = string(&body, "wireguard_public_key")?
        .filter(|k| current.wireguard_public_key.as_deref() != Some(*k));
    let lan_ip = address(&body, "lan_ip")?.filter(|ip| *ip != current.lan_ip);
    let wireguard_ip = address(&body, "wireguard_ip")?.filter(|ip| *ip != current.wireguard_ip);
    if let Some(Some(ip)) = &lan_ip {
        // Orbit's rule: unique on the node's network, its Cluster's members or the nodes outside every Cluster.
        let cluster = db::clusters::cluster_of(&current.name).await?;
        if let Some(holder) = db::clusters::lan_ip_holder(ip, &current.name, cluster).await? {
            return Err(ApiError::conflict(
                "cluster.lan_ip_conflict",
                format!("node {holder} on the same network already has the LAN address {ip}"),
            ));
        }
    }
    if let Some(Some(ip)) = &wireguard_ip {
        let vpn = &state.vpn;
        let inside = ip.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| {
            crate::private_dns::VpnSettings {
                address: ip,
                ..(**vpn).clone()
            }
            .subnet()
                == vpn.subnet()
                && ip != vpn.address
        });
        if !inside {
            return Err(ApiError::validation(format!(
                "The WireGuard address must lie inside {} and not be the hub's address.",
                vpn.subnet()
            )));
        }
        if let Some(holder) = db::clusters::wireguard_ip_holder(ip, &current.name).await? {
            return Err(ApiError::conflict(
                "node.wireguard_ip_taken",
                format!("node {holder} already has the WireGuard address {ip}"),
            ));
        }
    }
    if let Some(n) = name
        && !valid_name(n)
    {
        return Err(ApiError::validation(
            "The name field must be 1 to 63 letters, digits, - or _.",
        ));
    }
    if let Some(p) = platform
        && !PLATFORMS.contains(&p)
    {
        return Err(ApiError::validation(format!(
            "The selected platform is invalid; platforms are {}.",
            PLATFORMS.join(", ")
        )));
    }
    if let Some(k) = key
        && !canonical_key(k)
    {
        return Err(ApiError::validation(
            "The WireGuard public key must be canonical base64 for exactly 32 bytes.",
        ));
    }
    // Orbit's rule: enrollment observes a managed node's platform, so only a node whose agent never connected and that
    // holds no role takes one here.
    if platform.is_some() && (current.seal_key.is_some() || !current.roles.is_empty()) {
        return Err(ApiError::conflict(
            "node.platform_managed",
            format!(
                "only an unmanaged node, whose agent never connected and that holds no role, takes a platform; node {node} is managed"
            ),
        ));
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
    // A rename changes every record keyed by the name; nothing may run on the node meanwhile.
    let _claim = match name {
        Some(new) => {
            if current.seal_key.is_some() {
                return Err(ApiError::conflict(
                    "node.rename_managed",
                    format!(
                        "node {node}'s agent connects as {node}: its name is the agent's NATS identity and stays"
                    ),
                ));
            }
            if db::get_node(new).await?.is_some() {
                return Err(ApiError::validation(format!(
                    "The name [{new}] is already registered."
                )));
            }
            let held = claim(&state, &node)?;
            if sdb::has_running_operation(&node).await? {
                return Err(ApiError::conflict(
                    "node.busy",
                    format!("an Operation still runs on node {node}"),
                ));
            }
            Some(held)
        }
        None => None,
    };
    let unchanged = name.is_none()
        && platform.is_none()
        && key.is_none()
        && lan_ip.is_none()
        && wireguard_ip.is_none();
    let renamed = name.unwrap_or(&current.name).to_owned();
    super::transaction(async || {
        if let Some(p) = platform {
            sdb::set_platform(&current.name, p).await?;
        }
        if let Some(k) = key {
            sdb::set_wireguard_key(&current.name, k).await?;
        }
        if let Some(ip) = &lan_ip {
            db::clusters::set_lan_ip(&current.name, ip.as_deref()).await?;
        }
        if let Some(ip) = &wireguard_ip {
            db::clusters::set_wireguard_ip(&current.name, ip.as_deref()).await?;
        }
        if let Some(new) = name {
            sdb::rename(&current.name, new).await?;
        }
        Ok(())
    })
    .await?;
    let n = find_node(&renamed).await?;
    let tools = db::tools::list(&n.name).await?;
    let mut reply = json!({"data": view(&state, n, &tools, false)});
    if unchanged {
        // Orbit's `UpdateNodeResult::Unchanged`: nothing was written.
        reply["meta"] = json!({"skipped": "node.unchanged"});
    }
    Ok(Json(reply))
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
                "The force field must be true or false.",
            ));
        }
    };
    let from = string(&body, "from")?;
    if !relocate::RELOCATABLE.contains(&role.as_str()) {
        return Err(ApiError::validation(format!(
            "Role [{role}] cannot be relocated; relocatable roles are {}.",
            relocate::RELOCATABLE.join(", ")
        )));
    }
    if !force {
        return Err(ApiError::validation(
            "Use force to relocate this node role.",
        ));
    }
    let holders = sdb::role_holders(&role).await?;
    if holders.is_empty() {
        return Err(ApiError::validation(format!(
            "Role [{role}] is not assigned."
        )));
    }
    let source = match from {
        Some(f) => {
            find_node(f).await?;
            if !holders.iter().any(|(n, _)| n == f) {
                return Err(ApiError::validation(format!(
                    "The source does not own this transfer: node {f} has no role {role}."
                )));
            }
            f.to_owned()
        }
        None => match holders.as_slice() {
            [(only, _)] => only.clone(),
            _ => {
                return Err(ApiError::validation(format!(
                    "Role [{role}] is on several nodes; name the one it leaves with from."
                )));
            }
        },
    };
    if source == target.name {
        return Err(ApiError::validation(
            "The source does not own this transfer: the role is already on this node.",
        ));
    }
    if target.roles.iter().any(|r| r.role == role) {
        return Err(ApiError::conflict(
            "role.exists",
            format!("node {node} already has role {role}"),
        ));
    }
    let status = holders
        .iter()
        .find(|(n, _)| *n == source)
        .map(|(_, s)| s.as_str());
    if status != Some("active") {
        return Err(ApiError::conflict(
            "role.busy",
            format!(
                "Role [{role}] cannot relocate from status [{}].",
                status.unwrap_or("none")
            ),
        ));
    }
    if role == "ingress"
        && !crate::db::caddy::get(&source)
            .await?
            .is_some_and(|a| a.status != crate::db::caddy::status::RESTORED)
    {
        return Err(ApiError::conflict(
            "ingress.sites_unknown",
            format!("Orbit does not serve node {source}'s public sites; adopt its Caddy first"),
        ));
    }
    let source_node = find_node(&source).await?;
    if target.platform != "linux" || source_node.platform != "linux" {
        return Err(ApiError::validation(
            "Role relocation requires two Linux nodes.",
        ));
    }
    let claim = state
        .node_locks
        .claim(&[source.clone(), node.clone()])
        .map_err(|held| {
            ApiError::conflict("node.busy", format!("another Operation holds node {held}"))
        })?;
    db::set_role(&node, &role, "pending", chrono::Utc::now()).await?;
    let (r2, from2, to2) = (role.clone(), source.clone(), node.clone());
    let op = operations::start(
        &state,
        &node,
        relocate::KIND,
        json!({"role": role, "from": source}),
        move |s| async move {
            let res = relocate::job(s, r2, from2, to2).await;
            drop(claim);
            res
        },
    )
    .await?;
    Ok(accepted(op))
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
