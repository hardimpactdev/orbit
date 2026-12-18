//! Admission for the composite role relocation job.

use axum::{body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use serde_json::Value;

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
    let Some(playbook) = relocate::admitting(&role) else {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] cannot be relocated; relocatable roles are {}.",
                relocate::relocatable().join(", ")
            ),
        ));
    };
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
        let input = relocate::input(
            playbook,
            relocate::Admission {
                state: &state,
                source: &current_source,
                target: &current_target,
            },
        )
        .await?;
        db::set_role(&node, &role, "pending", chrono::Utc::now()).await?;
        Ok(operations::record(&node, relocate::KIND, input).await?)
    })
    .await?;
    let job = op.clone();
    operations::run_held(&state, op.clone(), claim, move |s| relocate::job(s, job));
    Ok(accepted(op))
}
