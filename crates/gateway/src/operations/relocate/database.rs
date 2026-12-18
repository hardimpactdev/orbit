//! The `database` playbook: moves every database server the source runs to the target, PostgreSQL, MySQL and Valkey
//! alike, then retires the source.
//!
//! The target takes the role and commits its cutover before any server moves, so a failure while it prepares rolls only
//! the target back and leaves every server where it ran. [`Playbook::transfer`] and [`Playbook::verify`] stay empty for
//! that reason, and admission checks the target's eligibility apart from its role, which it only takes while it
//! prepares. After the cutover [`Playbook::retire`] verifies the target holds the role, then moves the servers one at a
//! time in slug order with the single server transfer ([`transfer::transfer`]) in a step scope of its own (`s<id>`), so
//! the transfers' steps and order ids never meet and a resumed relocation goes on with the server it was moving.
//!
//! A transfer that fails before its ownership switch puts only that server back on the source; one that fails after it
//! goes forward and leaves the server on the target. Either way the relocation stops there and fails as
//! `role.relocate_incomplete`, naming the moved, remaining and failed servers and the transfer's own reason. The target
//! keeps `database` and every moved server. A new request for the same source and target then continues: it finishes
//! the server that switched without going back (its recorded steps carry over, so it neither exports again nor returns
//! to the source), moves what is still on the source, and retires it.
//!
//! While the relocation runs no database server is created on either node and no independent transfer moves one in or
//! out ([`db::role_relocation_running`]); the relocation holds each server it moves and every Instance attached to one.

use std::collections::BTreeSet;

use futures::future::BoxFuture;
use orbit_gateway_databases::api::databases::{self as api, transfer};
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, busy};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, databases as ddb},
    locks::{Key, ResourceKind},
    operations::{JobError, JobResult, db_err, in_step_scope, kinds, load_step, record_step},
};

pub(super) struct Database;

/// The step a moved server records, outside its own scope, with its transfer's result.
fn moved_step(id: i64) -> String {
    format!("server.{id}.moved")
}

/// The step scope of server `id`'s transfer.
fn scope(id: i64) -> String {
    format!("s{id}")
}

/// The step the plan of a server's transfer records inside its scope, so a resumed or continued transfer keeps its
/// archive name, addresses and attached Instances.
const PLAN: &str = "plan";

/// The step the single server transfer records, in its scope, in the transaction of its ownership switch.
const SWITCH: &str = "forward.switch";

fn server_key(id: i64) -> Key {
    Key::new(ResourceKind::DatabaseServer, id.to_string())
}

impl Playbook for Database {
    fn role(&self) -> &'static str {
        "database"
    }

    fn admits(&self) -> bool {
        true
    }

    fn continues(&self) -> bool {
        true
    }

    /// Records the servers to move as `server_ids`, those an earlier relocation left switched first and the source's
    /// own after them by slug, and the Instances attached to any of them as `instance_ids`. Refuses before anything
    /// changes when a server cannot move.
    fn admit<'a>(
        &'a self,
        admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(admission))
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            move_servers(m).await?;
            m.retire_source().await
        })
    }
}

/// `409 operation.target_busy` when another Operation holds server `id` or runs on it.
async fn ensure_server_free(a: &Admission<'_>, id: i64) -> ApiResult<()> {
    if a.state.locks.held_by_other(&server_key(id), None)
        || ddb::has_running_server_operation(id, kinds::databases::SERVER_FENCED).await?
    {
        return Err(busy());
    }
    Ok(())
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let (source, target) = (a.source.name.as_str(), a.target.name.as_str());
    let mut server_ids = Vec::new();
    let mut instance_ids = BTreeSet::new();
    let switched = switched_before(&a).await?;
    if let Some((plan, _)) = &switched {
        ensure_server_free(&a, plan.server_id).await?;
        transfer::check_attached_free(&plan.slug, &plan.instance_ids).await?;
        server_ids.push(plan.server_id);
        instance_ids.extend(plan.instance_ids.iter().copied());
    }
    let servers = ddb::list_all_servers_on_node(source).await?;
    for s in &servers {
        if s.status != "active" {
            return Err(ApiError::conflict(
                "database.server_inactive",
                format!("database server {} is {}", s.slug, s.status),
            ));
        }
        ensure_server_free(&a, s.id).await?;
    }
    if !servers.is_empty() {
        api::require_database_online(a.state, a.source)?;
    }
    if !servers.is_empty() || switched.is_some() {
        // The target takes the `database` role only while it prepares; the role is checked once it holds it.
        transfer::eligible_destination(a.state, a.target)?;
    }
    for s in &servers {
        transfer::check_port_free(target, s).await?;
        let attached = ddb::attached_instances(s.id).await?;
        transfer::check_attached_free(&s.slug, &attached).await?;
        server_ids.push(s.id);
        instance_ids.extend(attached);
    }
    let mut fields = Map::new();
    fields.insert("server_ids".into(), json!(server_ids));
    fields.insert(
        "instance_ids".into(),
        json!(instance_ids.into_iter().collect::<Vec<_>>()),
    );
    if let Some((plan, address)) = switched {
        fields.insert(
            "switched".into(),
            json!({"plan": plan.input(), "address": address}),
        );
    }
    Ok(fields)
}

/// The last relocation of `database` from the source to the target, when it failed and the target kept the role: the
/// request continues it.
async fn last_failed(a: &Admission<'_>) -> ApiResult<Option<db::Operation>> {
    let holds = a
        .target
        .roles
        .iter()
        .any(|r| r.role == "database" && r.status == "active");
    if !holds {
        return Ok(None);
    }
    Ok(
        db::last_role_relocation(&a.source.name, &a.target.name, "database")
            .await?
            .filter(|op| op.status == db::Status::Failed),
    )
}

/// The server the relocation this request continues switched to the target without finishing its move, as its failure
/// records it: the transfer plan and the address it switched to. Its Instances may still point at the source, or the
/// source may still keep its stopped volume; the continuation finishes it and never moves it back.
async fn switched_before(a: &Admission<'_>) -> ApiResult<Option<(transfer::Plan, Value)>> {
    let Some(last) = last_failed(a).await? else {
        return Ok(None);
    };
    let switched = last
        .result
        .as_ref()
        .map_or(&Value::Null, |r| &r["switched"]);
    let Some(plan) = transfer::Plan::from_input(&switched["plan"]) else {
        return Ok(None);
    };
    let on_target = ddb::get_server_by_id(plan.server_id)
        .await?
        .is_some_and(|s| s.node == a.target.name);
    if !on_target || plan.destination != a.target.name || plan.source != a.source.name {
        return Ok(None);
    }
    Ok(Some((plan, switched["address"].clone())))
}

/// Moves each admitted server in turn once the target holds the role. Stops at the first that fails, as
/// `role.relocate_incomplete`.
async fn move_servers(m: &Movement) -> Result<(), JobError> {
    if m.server_ids.is_empty() {
        return Ok(());
    }
    let role = db::get_role(&m.to, "database").await.map_err(db_err)?;
    if !role.is_some_and(|r| r.status == "active") {
        return Err(JobError::coded(
            "database.node_role_missing",
            format_args!("node {} has no active database role", m.to),
        ));
    }
    // A continued server goes on past its switch: its scope starts with the plan and the switch the failed relocation
    // recorded, so its transfer finishes the move and never exports again nor goes back to the source.
    if let Some(plan) = transfer::Plan::from_input(&m.switched["plan"]) {
        in_step_scope(&scope(plan.server_id), async {
            record_step(PLAN, &plan.input()).await?;
            record_step(SWITCH, &json!({"address": m.switched["address"]})).await
        })
        .await?;
    }
    let mut moved = Vec::new();
    for &id in &m.server_ids {
        if let Err(error) = move_server(m, id).await {
            return Err(incomplete(m, &moved, id, error).await);
        }
        moved.push(id);
    }
    Ok(())
}

/// Moves one server in its own step scope, or answers at once when it already moved.
async fn move_server(m: &Movement, id: i64) -> Result<(), JobError> {
    let done = moved_step(id);
    if load_step(&done).await?.is_some() {
        return Ok(());
    }
    let out = in_step_scope(&scope(id), async {
        let plan = match load_step(PLAN).await? {
            Some(input) => transfer::Plan::from_input(&input)
                .ok_or_else(|| format!("invalid recorded transfer plan of database server {id}"))?,
            None => match plan(m, id).await? {
                Ok(plan) => plan,
                Err(already) => return Ok(already),
            },
        };
        transfer::transfer(m.state.clone(), plan).await
    })
    .await?;
    record_step(&done, &out).await?;
    Ok(())
}

/// The plan of server `id`'s transfer, recorded in the transaction that marks it `transferring`; or, when an earlier
/// relocation already moved it, what it answers instead.
async fn plan(m: &Movement, id: i64) -> Result<Result<transfer::Plan, Value>, JobError> {
    let server = ddb::get_server_by_id(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("database server {id} was removed during relocation"))?;
    if server.node != m.from {
        return Ok(Err(
            json!({"server_id": id, "slug": server.slug, "destination": server.node}),
        ));
    }
    let coded = |e: ApiError| JobError::coded(e.code, e.message);
    let target = db::get_node(&m.to)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("node {} was removed", m.to))?;
    let address = crate::api::private_address(&target).map_err(coded)?;
    transfer::check_port_free(&m.to, &server)
        .await
        .map_err(coded)?;
    let instance_ids = ddb::attached_instances(id).await.map_err(db_err)?;
    let plan = transfer::Plan {
        server_id: id,
        slug: server.slug.clone(),
        driver: server.driver.clone(),
        source: m.from.clone(),
        destination: m.to.clone(),
        address: address.to_string(),
        transfer: uuid::Uuid::new_v4().simple().to_string(),
        previous: server.status.clone(),
        instance_ids,
    };
    let begun = db::transaction(async |_| {
        let Some(previous) = ddb::begin_server_transfer(id, chrono::Utc::now()).await? else {
            return Ok(None);
        };
        let plan = transfer::Plan {
            previous,
            ..plan.clone()
        };
        record_step(PLAN, &plan.input())
            .await
            .map_err(laravel::Error::msg)?;
        Ok(Some(plan))
    })
    .await
    .map_err(db_err)?;
    begun.map(Ok).ok_or_else(|| {
        JobError::coded(
            "database.server_inactive",
            format_args!("database server {} is no longer active", server.slug),
        )
    })
}

/// The failure a relocation ends with when server `failed` did not finish its move: the servers still on the source
/// remain for a continuing request, and so does `failed` when its transfer went past its switch.
async fn incomplete(m: &Movement, moved: &[i64], failed: i64, error: JobError) -> JobError {
    // The steps go with the Operation: the failure keeps what a continuation needs to finish a switched server.
    let carried = in_step_scope(&scope(failed), async {
        let plan = load_step(PLAN).await.ok().flatten()?;
        let switch = load_step(SWITCH).await.ok().flatten()?;
        Some(json!({"plan": plan, "address": switch["address"]}))
    })
    .await;
    let mut remaining = Vec::new();
    let mut failed_server = None;
    for &id in &m.server_ids {
        let server = ddb::get_server_by_id(id).await.ok().flatten();
        if id == failed {
            failed_server = server.clone();
        }
        if !moved.contains(&id) && server.is_some_and(|s| s.node == m.from) {
            remaining.push(id);
        }
    }
    let switched = carried.is_some() || failed_server.as_ref().is_some_and(|s| s.node == m.to);
    let slug = failed_server.map_or_else(|| failed.to_string(), |s| s.slug);
    let failed_error = orbit_redact::redact_credentials(&error.to_string());
    let failed_code = error.code().to_owned();
    let state = if switched {
        "runs on the target since its switch but did not finish its move"
    } else {
        "did not move"
    };
    JobError::coded(
        "role.relocate_incomplete",
        format_args!(
            "Database server {slug} {state} to {}: {failed_error}. The target keeps database and the moved servers; \
             relocate again to move the rest",
            m.to
        ),
    )
    .with_details(json!({
        "code": "role.relocate_incomplete",
        "moved_server_ids": moved,
        "remaining_server_ids": remaining,
        "failed_server_id": failed,
        "failed_server": slug,
        "failed_code": failed_code,
        "failed_error": failed_error,
        "switched": carried,
    }))
}

#[cfg(test)]
#[path = "database_tests.rs"]
mod tests;
