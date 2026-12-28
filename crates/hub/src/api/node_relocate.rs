//! Admission for the composite role relocation job.

use axum::{body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use serde_json::Value;

use super::{
    ApiError, ApiResult, accepted,
    nodes::{
        assigned_role_conflict, check_managed_node_eligible, check_role, check_role_mutable,
        ensure_no_node_claim, ensure_no_running_node_operation, find_node,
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
    // A role protected from generic mutation moves only through its own playbook: `node:role:add` and
    // `node:role:remove` still refuse it.
    if !playbook.overrides_immutability() {
        check_role_mutable(&role)?;
    }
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
            if !holders.iter().any(|(n, _)| n == f)
                && !continues_moved_row(playbook, &target, f, &role).await?
            {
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
            format!(
                "Role [{role}] conflicts with assigned role [{}].",
                orbit_proto::ownership_name(other)
            ),
        ));
    }
    let source_node = find_node(&source).await?;
    check_source(playbook, &state, &source_node)?;
    check_managed_node_eligible(&target, "Role relocation requires two managed Linux Nodes.")?;
    let status = holders
        .iter()
        .find(|(n, _)| *n == source)
        .map(|(_, s)| s.as_str());
    if !relocatable_from(playbook, status, continuation) {
        return Err(ApiError::validation(
            "role",
            format!(
                "Role [{role}] cannot relocate from status [{}].",
                status.unwrap_or("none")
            ),
        ));
    }
    ensure_no_node_claim(&state, &[source.clone(), node.clone()]).await?;
    let op = super::transaction(async || {
        ensure_no_node_claim(&state, &[source.clone(), node.clone()]).await?;
        ensure_no_running_node_operation(&source).await?;
        ensure_no_running_node_operation(&node).await?;
        let current_source = find_node(&source).await?;
        let current_target = find_node(&node).await?;
        check_source(playbook, &state, &current_source)?;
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
                format!(
                    "Role [{role}] conflicts with assigned role [{}].",
                    orbit_proto::ownership_name(other)
                ),
            ));
        }
        let source_status = current_source
            .roles
            .iter()
            .find(|r| r.role == role)
            .map(|r| r.status.as_str());
        if !relocatable_from(playbook, source_status, continuing) {
            return Err(ApiError::validation(
                "role",
                format!(
                    "Role [{role}] cannot relocate from status [{}].",
                    source_status.unwrap_or("none")
                ),
            ));
        }
        let mut input = relocate::input(
            playbook,
            relocate::Admission {
                state: &state,
                source: &current_source,
                target: &current_target,
            },
        )
        .await?;
        if continuing {
            input["continued"] = serde_json::json!(true);
        }
        let op = operations::record(&node, relocate::KIND, input).await?;
        if op.status == db::Status::Running {
            if continuing {
                relocate::record_continued(&op).await?;
            } else if !playbook.moves_row() {
                db::set_role(&node, &role, "pending", chrono::Utc::now()).await?;
            }
        }
        Ok(op)
    })
    .await?;
    let job = op.clone();
    operations::run(&state, op.clone(), move |s| relocate::job(s, job));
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

/// A relocation's source is a managed Linux node. A playbook that runs the source's side in-process
/// ([`relocate::Playbook::local_agentless_source`]) also takes the local agentless serving Hub, and refuses any other
/// agentless source with `422 role.relocate_agentless_remote`: no Orbit Agent there could carry out its side.
fn check_source(
    playbook: &'static dyn relocate::Playbook,
    state: &AppState,
    source: &db::Node,
) -> ApiResult<()> {
    if source.agent || !playbook.local_agentless_source() {
        return check_managed_node_eligible(
            source,
            "Role relocation requires two managed Linux Nodes.",
        );
    }
    if state.serving_node.as_deref() == Some(source.name.as_str()) {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "role.relocate_agentless_remote",
        format!(
            "Node [{}] runs no Orbit Agent and is not the serving Hub; only the local serving Hub can be an agentless source.",
            source.name
        ),
    ))
}

/// Whether `source`, which no longer holds `role`, is the source of a relocation the request continues: the playbook
/// [moves the row](relocate::Playbook::moves_row) at the cutover, so after it only the target holds the role.
async fn continues_moved_row(
    playbook: &'static dyn relocate::Playbook,
    target: &db::Node,
    source: &str,
    role: &str,
) -> ApiResult<bool> {
    Ok(playbook.moves_row()
        && target
            .roles
            .iter()
            .any(|r| r.role == role && r.status == "active")
        && relocate::continuing(playbook, source, &target.name).await?)
}

/// A relocation leaves an `active` source. A continuing one also leaves a source whose earlier retirement failed, one
/// its cutover left `removing` (an exclusive role such as `vpn`, whose source stops being `active` at the cutover), or
/// one whose row its cutover moved to the target ([`relocate::Playbook::moves_row`], such as `nats`).
fn relocatable_from(
    playbook: &'static dyn relocate::Playbook,
    status: Option<&str>,
    continuing: bool,
) -> bool {
    match (status, continuing) {
        (Some("active"), _) | (Some("failed" | "removing"), true) => true,
        (None, true) => playbook.moves_row(),
        _ => false,
    }
}
