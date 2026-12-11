//! Admission for the composite role relocation job.

use axum::{body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use serde_json::{Value, json};

use super::{
    ApiError, ApiResult, accepted,
    nodes::{
        assigned_role_conflict, check_managed_node_eligible, check_role, check_role_mutable,
        claim_node_operation, ensure_no_running_node_operation, find_node,
    },
};
use crate::{
    AppState,
    db::{self, node_settings as sdb},
    operations::{self, relocate},
};

use super::node_settings::{object, string};
pub fn routes(route: &mut super::Api<'_>) {
    route.post(
        "node:role:relocate",
        "/nodes/{node}/roles/{role}/relocate",
        relocate,
    );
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
    operations::run_held(&state, op.clone(), claim, move |s| relocate::job(s, job));
    Ok(accepted(op))
}

fn relocation_busy() -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        "Another Operation owns this target.",
    )
}

async fn ingress_routes(source: &db::Node, target: &db::Node) -> ApiResult<Vec<i64>> {
    if let Some(refusal) = db::node_removal::role_refusal(&source.name, "ingress").await?
        && refusal.code == "node.has_cluster"
    {
        return Err(ApiError::conflict(refusal.code, refusal.message));
    }
    if db::routes::public_operation_running(&source.name).await? {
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
        if route.status == "pending" && route.publication == "public" {
            return Err(relocation_busy());
        }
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
