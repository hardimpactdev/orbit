//! What a Gateway restart does to an Operation it does not resume.
//!
//! Only durable jobs resume ([`super::DURABLE`]). Every other Operation is short: it runs in its task, holds any
//! secret only there, and a restart ends it `failed` with [`ERROR`], so its caller runs it again. Its records then take
//! the state its own failure path writes, so nothing stays `pending` or `removing` and a retry is admitted: a role
//! turns `failed`, a removal gives back the status the record had, a Tool or Schedule records the failed step.

use chrono::Utc;

use super::kinds::{databases as database, routes as route};
use super::{
    conn, instances, kind,
    kinds::{self, firewall, schedules, tools},
};
use crate::db::{
    self, Operation, conn as cdb, databases as ddb, firewall as fdb, routes as rdb,
    schedules as sdb, tools as tdb,
};

/// The error code of an Operation a Gateway restart ended.
pub const CODE: &str = "operation.interrupted";

/// The error of an Operation a Gateway restart ended.
pub const ERROR: &str =
    "operation.interrupted: the Gateway restarted while this Operation ran; run it again";

/// Puts the records `op` changed into the state its failure path leaves.
pub async fn release(op: &Operation) -> db::Result<()> {
    let now = Utc::now();
    let text = |key: &str| op.input[key].as_str();
    let int = |key: &str| op.input[key].as_i64();
    match op.kind.as_str() {
        kind::NODE_ADD => {
            let roles: Vec<String> =
                serde_json::from_value(op.input["roles"].clone()).unwrap_or_default();
            db::fail_pending_roles(&op.node, &roles).await?;
        }
        kind::ROLE_ADD => {
            if let Some(role) = text("role") {
                fail_role_if(&op.node, role, "pending").await?;
            }
        }
        kind::ROLE_REMOVE => {
            if let Some(role) = text("role") {
                fail_removal_if_removing(&op.node, role).await?;
            }
        }
        kinds::ROLE_RELOCATE => {
            if let (Some(role), Some(from)) = (text("role"), text("from")) {
                fail_role_if(&op.node, role, "pending").await?;
                fail_removal_if_removing(from, role).await?;
            }
        }
        kind::NODE_REMOVE => {
            let removing: Vec<String> = db::get_node(&op.node)
                .await?
                .map(|n| n.roles)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.status == "removing")
                .map(|r| r.role)
                .collect();
            db::fail_removing_roles(&op.node, &removing).await?;
            db::node_removal::release(&op.node).await?;
        }
        kind::NODE_CONVERGE => {
            let nodes: Vec<String> = if op.node == kinds::CONVERGE_MANY {
                serde_json::from_value(op.input["nodes"].clone()).unwrap_or_default()
            } else {
                vec![op.node.clone()]
            };
            for node in nodes {
                for tool in tdb::list(&node).await? {
                    if matches!(tool.status.as_str(), "installing" | "updating") {
                        let verb = if tool.status == "installing" {
                            "install"
                        } else {
                            "update"
                        };
                        tdb::set_failed(tool.id, verb, CODE, now).await?;
                    }
                }
            }
        }
        instances::CREATE | kinds::INSTANCE_CLONE => {
            if let Some(id) = int("instance_id") {
                db::instances::set_status(id, db::instances::status::FAILED, now).await?;
            }
        }
        instances::DESTROY => {
            if let Some(id) = int("instance_id") {
                for r in rdb::for_instance(id).await? {
                    if r.status == "removing" {
                        rdb::set_status(r.id, "active", now).await?;
                    }
                }
                db::instances::set_status(id, db::instances::status::FAILED, now).await?;
            }
        }
        kinds::INSTANCE_ROLLBACK => {
            db::deployments::finish(
                &op.id.to_string(),
                &db::deployments::Finish {
                    error_code: Some(CODE.into()),
                    ..Default::default()
                },
                now,
            )
            .await?;
        }
        conn::HOLD => {
            if let Some(held) = int("held_id")
                && cdb::get_held(held)
                    .await?
                    .is_some_and(|h| h.status == cdb::status::ISSUING)
            {
                cdb::mark_held_revoking(held, now).await?;
            }
        }
        database::SERVER_CREATE => {
            if let Some(slug) = text("slug")
                && let Some(server) = ddb::get_server(slug).await?
                && server.status == "pending"
            {
                ddb::set_server_status(server.id, "failed", None, now).await?;
            }
        }
        database::SERVER_DESTROY => {
            if let (Some(slug), Some(previous)) = (text("slug"), text("previous"))
                && let Some(server) = ddb::get_server(slug).await?
                && server.status == "removing"
            {
                ddb::set_server_status(server.id, previous, None, now).await?;
            }
        }
        database::CREATE | database::DESTROY => {
            let in_progress = if op.kind == database::CREATE {
                "pending"
            } else {
                "removing"
            };
            if let Some(slug) = text("slug")
                && let Some(d) = ddb::get_database(slug).await?
                && d.status == in_progress
            {
                ddb::set_database_status(d.id, "failed", now).await?;
            }
        }
        route::CREATE => {
            if let Some(id) = int("route_id")
                && rdb::get(id).await?.is_some_and(|r| r.status == "pending")
            {
                rdb::set_status(id, "failed", now).await?;
            }
        }
        route::DESTROY => {
            if let (Some(id), Some(previous)) = (int("route_id"), text("previous"))
                && rdb::get(id).await?.is_some_and(|r| r.status == "removing")
            {
                rdb::set_status(id, previous, now).await?;
            }
        }
        tools::INSTALL | tools::UPDATE | tools::REMOVE => {
            let verb = match op.kind.as_str() {
                tools::INSTALL => "install",
                tools::UPDATE => "update",
                _ => "remove",
            };
            if let Some(id) = int("tool_id")
                && tdb::get(id).await?.is_some()
            {
                tdb::set_failed(id, verb, CODE, now).await?;
            }
        }
        tools::CONVERGE => {
            let ids: Vec<i64> =
                serde_json::from_value(op.input["tool_ids"].clone()).unwrap_or_default();
            for id in ids {
                if let Some(tool) = tdb::get(id).await?
                    && matches!(tool.status.as_str(), "installing" | "updating")
                {
                    let verb = if tool.status == "installing" {
                        "install"
                    } else {
                        "update"
                    };
                    tdb::set_failed(id, verb, CODE, now).await?;
                }
            }
        }
        tools::APT_REPOSITORY_ADD | tools::APT_REPOSITORY_REMOVE => {
            if let Some(id) = int("repository_id")
                && tdb::get_repository(id).await?.is_some()
            {
                tdb::set_repository_status(id, "failed", Some(CODE), now).await?;
            }
        }
        schedules::CREATE | schedules::DESTROY => {
            if let Some(id) = text("schedule_id")
                && sdb::get(id).await?.is_some_and(|s| {
                    matches!(
                        s.status.as_str(),
                        sdb::status::PROVISIONING | sdb::status::REMOVING
                    )
                })
            {
                sdb::set_state(id, sdb::status::FAILED, Some((CODE, "interrupted")), now).await?;
            }
        }
        firewall::ALLOW | firewall::DENY | firewall::REMOVE => {
            if let Some(id) = int("rule_id") {
                fdb::set_status(id, fdb::status::FAILED, Some(CODE), now).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Marks `role` on `node` `failed` when it still has status `from`.
async fn fail_role_if(node: &str, role: &str, from: &str) -> db::Result<()> {
    if db::get_role(node, role)
        .await?
        .is_some_and(|r| r.status == from)
    {
        db::set_role(node, role, "failed", Utc::now()).await?;
    }
    Ok(())
}

/// A removal the restart cut off may have changed the host: the role turns `failed`, as a failed removal leaves it.
async fn fail_removal_if_removing(node: &str, role: &str) -> db::Result<()> {
    if db::get_role(node, role)
        .await?
        .is_some_and(|r| r.status == "removing")
    {
        db::fail_role_removal(node, role, Utc::now()).await?;
    }
    Ok(())
}
