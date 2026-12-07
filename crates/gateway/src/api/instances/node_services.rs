//! `instance:node-service:list`, `instance:node-service:attach` and `instance:node-service:detach`
//! (`instance.node_service_detach`): explicit TCP service targets on a Node Process for an Instance.
//!
//! Ported from Orbit's `InstanceNodeServiceTargetsController`, `AttachInstanceNodeServiceTargetRequest`,
//! `AttachInstanceNodeServiceTargetAction`, `DetachInstanceNodeServiceTargetAction`, `InstanceNodeServiceTargets`
//! and `InstanceNodeServiceProcessRemovalGuard`. Left out: host-checkout migration gates (`instance:migrate`,
//! `node_service_runtime_cleanup_required`), since every Omega Instance runs in a container.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::find;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted, data},
    db::{
        self, databases as ddb,
        instances::{self as idb, Instance, status as instance_status},
        node_services::{self as nsdb, NewNodeServiceTarget, NodeServiceTarget},
        processes::{self as pdb, Process},
    },
    operations::{self, JobResult, attach, db_err, instances as iops},
};

/// Operation kind for `instance:node-service:detach`.
pub const DETACH_KIND: &str = "instance.node_service_detach";

/// Infrastructure ports that Orbit reserves on every node (Orbit's `InstanceNodeServiceTargets::assertPortAllowed`).
const RESERVED_PORTS: &[u16] = &[22, 80, 443, 2375, 2376, 8443];

/// Development band reserved on same-node containers (`5173..=5199`).
const DEV_BAND_START: u16 = 5173;
const DEV_BAND_END: u16 = 5199;

pub fn routes(route: &mut Router) {
    route.get("/instances/{instance}/node-service-targets", list);
    route.post("/instances/{instance}/node-service-targets", attach);
    route.delete(
        "/instances/{instance}/node-service-targets/{target}",
        detach,
    );
}

fn record_view(t: &NodeServiceTarget) -> Value {
    json!({
        "id": t.id,
        "instance_id": t.instance_id,
        "node": t.node,
        "process_id": t.process_id,
        "protocol": t.protocol,
        "port": t.port,
        "host_env_key": t.host_env_key,
        "port_env_key": t.port_env_key,
    })
}

fn attach_view(t: &NodeServiceTarget, changed: bool) -> Value {
    json!({
        "id": t.id,
        "instance_id": t.instance_id,
        "node": t.node,
        "process_id": t.process_id,
        "protocol": t.protocol,
        "port": t.port,
        "host_env_key": t.host_env_key,
        "port_env_key": t.port_env_key,
        "changed": changed,
        "reason_code": if changed { Value::Null } else { json!("instance.node_service_target_unchanged") },
    })
}

fn valid_env_key(key: &str) -> bool {
    (1..=255).contains(&key.len())
        && key
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// One parsed Docker TCP publication (`[bind_ip:]published_port:container_port[/tcp]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpPublication {
    pub bind_address: Option<String>,
    pub published_port: u16,
    pub container_port: u16,
}

/// Parses a Docker port string for TCP; returns `None` for UDP or malformed specs.
pub fn parse_tcp_port(spec: &str) -> Option<TcpPublication> {
    if spec.contains('/') && !spec.ends_with("/tcp") {
        return None;
    }
    let clean = spec.strip_suffix("/tcp").unwrap_or(spec);
    let parts: Vec<&str> = clean.split(':').collect();
    let (bind, host_port, container_port) = match parts.as_slice() {
        [h, c] => (None, *h, *c),
        [ip, h, c] => {
            let bind = if ip.is_empty() {
                None
            } else {
                Some((*ip).to_owned())
            };
            (bind, *h, *c)
        }
        _ => return None,
    };
    let published_port = host_port.parse::<u16>().ok().filter(|p| *p > 0)?;
    let container_port = container_port.parse::<u16>().ok().filter(|p| *p > 0)?;
    Some(TcpPublication {
        bind_address: bind,
        published_port,
        container_port,
    })
}

/// TCP publications grouped by published host port from a Docker Process spec.
pub fn tcp_publications(
    runtime: &str,
    spec: &Map<String, Value>,
) -> BTreeMap<u16, Vec<TcpPublication>> {
    let mut map: BTreeMap<u16, Vec<TcpPublication>> = BTreeMap::new();
    if runtime != "docker" {
        return map;
    }
    let Some(ports) = spec.get("ports").and_then(Value::as_array) else {
        return map;
    };
    for entry in ports {
        if let Some(s) = entry.as_str()
            && let Some(pub_port) = parse_tcp_port(s)
        {
            map.entry(pub_port.published_port)
                .or_default()
                .push(pub_port);
        }
    }
    map
}

/// Resolves the reachable private IPv4 address for an attached Node service target on `service_node` from `instance_node`.
/// Same-data-centre nodes sharing a `/24` LAN use `service_node.lan_ip` when the Process publishes on it; otherwise the
/// service node's WireGuard/private `host` address.
pub fn target_endpoint_address(
    instance_node: &db::Node,
    service_node: &db::Node,
    process: &Process,
    port: u16,
) -> Option<Ipv4Addr> {
    let pubs = tcp_publications(&process.runtime, &process.spec);
    let entries = pubs.get(&port)?;
    if let (Some(i_lan), Some(s_lan)) = (
        instance_node
            .lan_ip
            .as_deref()
            .and_then(|s| s.parse::<Ipv4Addr>().ok()),
        service_node
            .lan_ip
            .as_deref()
            .and_then(|s| s.parse::<Ipv4Addr>().ok()),
    ) && db::same_lan_subnet(i_lan, s_lan)
        && entries.iter().any(|p| {
            p.bind_address
                .as_deref()
                .is_some_and(|b| b == s_lan.to_string())
        })
    {
        return Some(s_lan);
    }
    service_node
        .host
        .parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
}

async fn assert_instance_mutable(i: &Instance) -> ApiResult<()> {
    let mut holding = iops::holding_kinds().to_vec();
    holding.push(DETACH_KIND);
    if i.status != instance_status::ACTIVE || idb::busy(i.id, &holding).await? {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            "The Instance is busy with another lifecycle operation.",
        ));
    }
    Ok(())
}

/// Checks whether a Process can be destroyed (no Instance Node service targets may reference it).
pub async fn assert_process_removable(p: &Process) -> ApiResult<()> {
    let deps = nsdb::list_for_process(p.id).await?;
    if deps.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = deps
        .iter()
        .map(|d| format!("instance {}", d.instance_id))
        .collect();
    Err(ApiError::conflict(
        "process.required_by_instance_node_service",
        format!(
            "Process [{}] is attached to {}. Detach those Node service targets before destroying the Process.",
            p.name,
            ids.join(", ")
        ),
    ))
}

/// Checks whether stopping a Process or updating its spec preserves all attached TCP publications.
pub async fn assert_endpoint_preserved(
    p: &Process,
    candidate_spec: Option<&Map<String, Value>>,
) -> ApiResult<()> {
    if candidate_spec.is_none() && p.desired_state != "running" {
        return Ok(());
    }
    let deps = nsdb::list_for_process(p.id).await?;
    if deps.is_empty() {
        return Ok(());
    }
    let before = tcp_publications(&p.runtime, &p.spec);
    let after = candidate_spec
        .map(|s| tcp_publications(&p.runtime, s))
        .unwrap_or_default();
    let canonical = |list: Option<&Vec<TcpPublication>>| -> Vec<String> {
        let mut out: Vec<String> = list
            .into_iter()
            .flatten()
            .map(|m| {
                format!(
                    "{}:{}:{}",
                    m.bind_address.as_deref().unwrap_or("0.0.0.0"),
                    m.published_port,
                    m.container_port
                )
            })
            .collect();
        out.sort();
        out
    };
    let mut blocked = Vec::new();
    for dep in deps {
        let port = u16::try_from(dep.port).unwrap_or(0);
        if candidate_spec.is_some()
            && canonical(before.get(&port)) == canonical(after.get(&port))
            && !before.get(&port).is_none_or(Vec::is_empty)
        {
            continue;
        }
        blocked.push(format!("instance {}", dep.instance_id));
    }
    if blocked.is_empty() {
        return Ok(());
    }
    blocked.sort();
    blocked.dedup();
    Err(ApiError::conflict(
        "process.node_service_endpoint_in_use",
        format!(
            "Process [{}] is attached to {}. Detach those Node service targets before stopping the Process or changing their TCP publication.",
            p.name,
            blocked.join(", ")
        ),
    ))
}

// ---- list ----

async fn list(Path(instance): Path<String>) -> ApiResult {
    let i = find(&instance).await?;
    let rows = nsdb::list_for_instance(i.id).await?;
    Ok(data(json!(
        rows.iter().map(record_view).collect::<Vec<_>>()
    )))
}

// ---- attach ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachBody {
    process_id: i64,
    #[serde(default = "default_protocol")]
    protocol: String,
    port: Option<u16>,
    host_env_key: String,
    port_env_key: String,
}

fn default_protocol() -> String {
    "tcp".into()
}

async fn resolve_port(
    i: &Instance,
    p: &Process,
    protocol: &str,
    requested: Option<u16>,
) -> ApiResult<u16> {
    if p.instance_id.is_some() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_process_missing",
            "Select a registered Orbit Node Process.",
        ));
    }
    if let Some(container) = &p.runtime_unit
        && ddb::server_uses_container(&p.node, container).await?
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_process_owned",
            "Select a standalone Node Process. This Process is owned by a Database server.",
        ));
    }
    if protocol != "tcp" {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_protocol_unsupported",
            "A Node service target supports TCP only.",
        ));
    }
    if p.desired_state != "running" {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_process_stopped",
            "Start the registered Node Process before attaching its service.",
        ));
    }
    let mappings = if p.status == "active" {
        tcp_publications(&p.runtime, &p.spec)
    } else {
        BTreeMap::new()
    };
    if requested.is_none() && mappings.len() > 1 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_port_required",
            "This Process publishes multiple TCP ports. Select one explicitly.",
        ));
    }
    let port = requested
        .or_else(|| mappings.keys().next().copied())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instance.node_service_port_unpublished",
                "The Process does not publish the selected TCP port.",
            )
        })?;
    let Some(entries) = mappings.get(&port) else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_port_unpublished",
            "The Process does not publish the selected TCP port.",
        ));
    };
    if RESERVED_PORTS.contains(&port) || ddb::server_has_port(&p.node, i64::from(port)).await? {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_port_reserved",
            "Orbit reserves this Node port for infrastructure; it cannot be attached as an application service.",
        ));
    }
    let service_node = db::get_node(&p.node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {} not found", p.node)))?;
    if p.node != i.node {
        // Every bind on this port must be a private IPv4 address belonging to the service node (WireGuard or LAN).
        let allowed_ips: Vec<Ipv4Addr> = [service_node.host.as_str()]
            .into_iter()
            .chain(service_node.lan_ip.as_deref())
            .filter_map(|s| s.parse::<Ipv4Addr>().ok())
            .filter(Ipv4Addr::is_private)
            .collect();
        let all_private_node = !allowed_ips.is_empty()
            && !entries.is_empty()
            && entries.iter().all(|m| {
                m.bind_address
                    .as_deref()
                    .and_then(|b| b.parse::<Ipv4Addr>().ok())
                    .is_some_and(|ip| allowed_ips.contains(&ip))
            });
        if !all_private_node {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instance.node_service_listener_private",
                "A remote target must publish only on its Node private IPv4 WireGuard or LAN address.",
            ));
        }
        return Ok(port);
    }
    // Same-node target: must not bind loopback-only, and must lie outside the dev port band.
    let eligible_local = entries.iter().any(|m| match m.bind_address.as_deref() {
        None | Some("0.0.0.0") => true,
        Some(ip) => ip
            .parse::<Ipv4Addr>()
            .ok()
            .is_some_and(|ip| ip.is_private() && !ip.is_loopback()),
    });
    if !eligible_local {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.node_service_listener_private",
            "The published port must bind to 0.0.0.0 or a private node/bridge address.",
        ));
    }
    if (DEV_BAND_START..=DEV_BAND_END).contains(&port) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.dev_band_reserved",
            "A same-Node target cannot publish in the 5173-5199 development band.",
        ));
    }
    Ok(port)
}

async fn attach(
    Path(instance): Path<String>,
    body: Result<Json<AttachBody>, JsonRejection>,
) -> ApiResult {
    let Json(b) = body?;
    if b.process_id < 1 {
        return Err(ApiError::validation(
            "process_id must be a positive integer",
        ));
    }
    if b.port == Some(0) {
        return Err(ApiError::validation("port must be between 1 and 65535"));
    }
    if !valid_env_key(&b.host_env_key) {
        return Err(ApiError::validation(
            "host_env_key must start with a letter or _ and hold up to 255 letters, digits or _",
        ));
    }
    if !valid_env_key(&b.port_env_key) {
        return Err(ApiError::validation(
            "port_env_key must start with a letter or _ and hold up to 255 letters, digits or _",
        ));
    }
    if b.host_env_key == b.port_env_key {
        return Err(ApiError::validation(
            "port_env_key must differ from host_env_key",
        ));
    }
    let result = crate::api::transaction(async || {
        let i = find(&instance).await?;
        assert_instance_mutable(&i).await?;
        let p = pdb::get_process(b.process_id).await?.ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "instance.node_service_process_missing",
                "Select a registered Orbit Node Process.",
            )
        })?;
        let port = resolve_port(&i, &p, &b.protocol, b.port).await?;
        if let Some(existing) =
            nsdb::find_by_keys(i.id, &b.host_env_key, &b.port_env_key).await?
            && existing.process_id == p.id
            && existing.node == p.node
            && existing.protocol == b.protocol
            && existing.port == i64::from(port)
        {
            return Ok(attach_view(&existing, false));
        }
        if nsdb::any_key_conflict(i.id, &b.host_env_key, &b.port_env_key).await? {
            return Err(ApiError::conflict(
                "instance.node_service_environment_conflict",
                "Another Node service target owns one of these environment keys. Detach it before attaching a correction.",
            ));
        }
        let target = nsdb::insert(
            &NewNodeServiceTarget {
                instance_id: i.id,
                node: &p.node,
                process_id: p.id,
                protocol: &b.protocol,
                port: i64::from(port),
                host_env_key: &b.host_env_key,
                port_env_key: &b.port_env_key,
            },
            Utc::now(),
        )
        .await?;
        Ok(attach_view(&target, true))
    })
    .await?;
    Ok(data(result))
}

// ---- detach ----

async fn detach(
    state: Inject<AppState>,
    Path((instance, target_raw)): Path<(String, String)>,
) -> ApiResult<Response> {
    let target_id = target_raw
        .parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::validation("target must be a positive integer"))?;
    let (i, target, op) = crate::api::transaction(async || {
        let i = find(&instance).await?;
        assert_instance_mutable(&i).await?;
        let target = nsdb::get(i.id, target_id).await?.ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "instance.node_service_target_missing",
                "The Node service target is not attached to this Instance.",
            )
        })?;
        let input = json!({
            "instance_id": i.id,
            "target_id": target.id,
            "process_id": target.process_id,
            "port": target.port,
        });
        let op = operations::record(&i.node, DETACH_KIND, input).await?;
        Ok((i, target, op))
    })
    .await?;
    let op_out = op.clone();
    operations::run(&state, op, move |s| detach_job(s, i, target));
    Ok(accepted(op_out))
}

async fn detach_job(state: AppState, i: Instance, target: NodeServiceTarget) -> JobResult {
    // Delete the attachment record first inside the job or after ACL withdrawal:
    // If the Instance has a container/live release on an online node, converge its ACL without this target;
    // if no container/release exists yet (or the node is offline on a metadata-only detach), remove the record.
    let has_runtime = i.container.is_some() || i.release_live.is_some();
    if has_runtime && operations::require_online(&state, &i.node).await.is_ok() {
        // Compute access without `target`.
        let access = attach::current_access_excluding(&i, &state.domain_suffix, Some(target.id))
            .await
            .map_err(db_err)?;
        let project = db::projects::get_project_by_id(i.project_id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("project {} not found", i.project_id))?;
        let app = iops::application(&i, &project);
        let mut params = json!({
            "instance_id": i.id,
            "application": app,
            "environment": {"set": [], "remove": []},
            "access": access,
        });
        if i.is_production() {
            params["flavor"] = json!("production");
        }
        operations::send_action(
            &state,
            &i.node,
            action::INSTANCE_CONNECTION_ENVIRONMENT,
            params,
        )
        .await?;
    }
    nsdb::delete(target.id).await.map_err(db_err)?;
    let mut out = attach_view(&target, true);
    out["detached"] = json!(true);
    Ok(out)
}
