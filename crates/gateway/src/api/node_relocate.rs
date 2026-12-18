//! Admission for the composite role relocation job.

use axum::{body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use serde_json::Value;

use super::{
    ApiError, ApiResult, accepted,
    nodes::{
        assigned_role_conflict, check_managed_node_eligible, check_role, check_role_mutable,
        ensure_no_exclusive_node_operation, ensure_no_running_node_operation, find_node,
        record_exclusive_node_operation,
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
        // A target that already holds the role (a continuing relocation) is no source.
        None => match holders
            .iter()
            .filter(|(n, _)| *n != target.name)
            .collect::<Vec<_>>()
            .as_slice()
        {
            [(only, _)] => only.clone(),
            [] => holders[0].0.clone(),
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
    let continuation = continues(playbook, &target, &source, &role).await?;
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
    if !relocatable_from(status, continuation) {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] cannot relocate from status [{}].",
                status.unwrap_or("none")
            ),
        ));
    }
    ensure_no_exclusive_node_operation(&state, &[source.clone(), node.clone()])?;
    let op = super::transaction(async || {
        ensure_no_exclusive_node_operation(&state, &[source.clone(), node.clone()])?;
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
        let continuing = continues(playbook, &current_target, &source, &role).await?;
        if continuing != continuation {
            return Err(relocate::busy());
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
        if !relocatable_from(source_status, continuing) {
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
        let op = record_exclusive_node_operation(&node, relocate::KIND, input).await?;
        if op.status == db::Status::Running {
            if continuing {
                relocate::record_continued(&op).await?;
            } else {
                db::set_role(&node, &role, "pending", chrono::Utc::now()).await?;
            }
        }
        Ok(op)
    })
    .await?;
    let deferred = op.status == db::Status::Queued;
    let job = op.clone();
    let (target_node, role_name) = (node.clone(), role.clone());
    operations::run(&state, op.clone(), move |s| async move {
        if deferred {
            super::transaction(async || {
                if continuation {
                    relocate::record_continued(&job).await?;
                } else {
                    db::set_role(&target_node, &role_name, "pending", chrono::Utc::now()).await?;
                }
                Ok(())
            })
            .await
            .map_err(|e| operations::JobError::coded(e.code, e.message))?;
        }
        relocate::job(s, job).await
    });
    Ok(accepted(op))
}

/// Whether the request continues a relocation of `role` from `source` that failed after its cutover: `target` already
/// holds the role `active` ([`relocate::continuing`]). A target holding the role otherwise refuses `409 role.exists`.
async fn continues(
    playbook: &'static dyn relocate::Playbook,
    target: &db::Node,
    source: &str,
    role: &str,
) -> ApiResult<bool> {
    let Some(held) = target.roles.iter().find(|r| r.role == role) else {
        return Ok(false);
    };
    if held.status == "active" && relocate::continuing(playbook, source, &target.name).await? {
        return Ok(true);
    }
    Err(ApiError::conflict(
        "role.exists",
        format!("node {} already has role {role}", target.name),
    ))
}

/// A relocation leaves an `active` source. A continuing one also leaves a source whose earlier retirement failed.
fn relocatable_from(status: Option<&str>, continuing: bool) -> bool {
    matches!(
        (status, continuing),
        (Some("active"), _) | (Some("failed"), true)
    )
}
