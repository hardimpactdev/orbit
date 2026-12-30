//! The `app-dev` playbook: moves every development Instance the source owns to the target, then retires the source.
//!
//! The target takes the role and commits its cutover before any Instance moves, so a failure while it prepares rolls
//! only the target back and leaves the source as it was. [`Playbook::transfer`] and [`Playbook::verify`] stay empty for
//! that reason. After the cutover the target serves `app-dev`, and [`Playbook::retire`] moves the Instances one at a
//! time, feature copies first and each default after them, with the single Instance transfer
//! ([`crate::operations::transfer`]) in a step scope of its own (`i<id>`), so the transfers' steps and order ids never
//! meet and a resumed relocation goes on with the Instance it was moving.
//!
//! A transfer that fails before its own cutover rolls back only that Instance; one that fails after it goes forward and
//! leaves the Instance on the target. Either way the relocation stops there and fails as `role.relocate_incomplete`,
//! naming the moved, remaining and failed Instances. The target keeps `app-dev` and every moved Instance. A new request
//! for the same source and target then continues: it moves what is still on the source and retires it.

use futures::future::BoxFuture;
use orbit_hub_instances::api::instances::transfer as admission;
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, busy};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, instances as idb},
    operations::{
        self, JobError, JobResult, db_err, in_step_scope, load_step, record_step, run_part,
        transfer,
    },
};

pub(super) struct AppDev;

/// The step a moved Instance records, outside its own scope, with its transfer's result.
fn moved_step(id: i64) -> String {
    format!("instance.{id}.moved")
}

/// The step the plan of an Instance's transfer records inside its scope, so a resumed transfer keeps its object name
/// and Conn port.
const PLAN: &str = "plan";

impl Playbook for AppDev {
    fn role(&self) -> &'static str {
        "app-dev"
    }

    fn continues(&self) -> bool {
        true
    }

    /// Records the source's development Instances as `instance_ids`, feature copies first and defaults last, and their
    /// Routes as `route_ids`. Production Instances stay. Refuses before anything changes when an Instance cannot move.
    fn admit<'a>(
        &'a self,
        admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(admission))
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(async move {
            move_instances(m).await?;
            m.retire_source().await
        })
    }
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let (source, target) = (a.source.name.as_str(), a.target.name.as_str());
    let instances = idb::development_on(source).await?;
    if !instances.is_empty() && a.source.settings.linux_arch() != a.target.settings.linux_arch() {
        return Err(ApiError::conflict(
            "instance.placement_conflict",
            "Development containers require the same CPU architecture on both nodes.",
        ));
    }
    let replicated: Vec<i64> = db::replicas::enabled(None)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let mut ordered = Vec::with_capacity(instances.len());
    let mut task_slots = 0;
    for i in &instances {
        if a.state
            .locks
            .held_by_other(&operations::instances::instance_key(i.id), None)
        {
            return Err(busy());
        }
        if i.status != idb::status::ACTIVE {
            return Err(ApiError::conflict(
                "instance.lifecycle_conflict",
                format!("instance {} is {}, not active", i.id, i.status),
            ));
        }
        // A default moves with its copies, which run on the source (or already on the target).
        let copies = idb::copy_nodes(i.id).await?;
        if let Some((copy, node)) = copies.iter().find(|(_, n)| n != source && n != target) {
            return Err(ApiError::conflict(
                "instance.default_has_copies",
                format!(
                    "copy {copy} of Instance {} runs on node {node} and uses its seed; move or destroy it first",
                    i.id
                ),
            ));
        }
        if replicated.contains(&i.id) {
            return Err(ApiError::conflict(
                "instance.transfer_replica_active",
                format!(
                    "Instance {} seeds an enabled replica; disable it before the move",
                    i.id
                ),
            ));
        }
        if admission::is_task_copy(i).await? {
            // An awake task copy runs a task's work: it moves only once it sleeps.
            if i.power != idb::power::ASLEEP {
                return Err(busy());
            }
            task_slots += db::nested_fleets::slot_weight(i.project_id).await?;
        }
        admission::guard_private_routes(i, target).await?;
        admission::refuse_nested_fleet(i).await?;
        admission::check_development(a.state, i, target).await?;
        ordered.push((i.has_own_seed() || !copies.is_empty(), i.id));
    }
    if task_slots > 0 {
        admission::check_task_capacity(a.target, task_slots).await?;
    }
    if has_conn(&ordered).await? {
        crate::api::instances::conn_address(a.target)?;
    }
    ordered.sort();
    let instance_ids: Vec<i64> = ordered.into_iter().map(|(_, id)| id).collect();
    let mut route_ids = Vec::new();
    for &id in &instance_ids {
        route_ids.extend(db::routes::for_instance(id).await?.iter().map(|r| r.id));
    }
    let mut fields = Map::new();
    fields.insert("instance_ids".into(), json!(instance_ids));
    if !route_ids.is_empty() {
        fields.insert("route_ids".into(), json!(route_ids));
    }
    Ok(fields)
}

/// Whether any of the Instances runs a Conn Server, which publishes on the target's private address.
async fn has_conn(ordered: &[(bool, i64)]) -> ApiResult<bool> {
    for &(_, id) in ordered {
        if db::conn::get(id).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Moves each admitted Instance in turn. Stops at the first that fails, as `role.relocate_incomplete`.
async fn move_instances(m: &Movement) -> Result<(), JobError> {
    let mut moved = Vec::new();
    for &id in &m.instance_ids {
        if let Err(error) = move_instance(m, id).await {
            return Err(incomplete(m, &moved, id, error).await);
        }
        moved.push(id);
    }
    Ok(())
}

/// Moves one Instance in its own step scope, or answers at once when it already moved.
async fn move_instance(m: &Movement, id: i64) -> Result<(), JobError> {
    let done = moved_step(id);
    if load_step(&done).await?.is_some() {
        return Ok(());
    }
    let out = in_step_scope(&format!("i{id}"), async {
        let recorded = load_step(PLAN).await?;
        let planned = recorded.is_some();
        let plan = match recorded {
            Some(input) => transfer::Plan::from_input(&input)
                .ok_or_else(|| format!("invalid recorded transfer plan of Instance {id}"))?,
            None => {
                let i = idb::get(id)
                    .await
                    .map_err(db_err)?
                    .ok_or_else(|| format!("Instance {id} was removed during relocation"))?;
                if i.node != m.from {
                    // An earlier relocation already moved it.
                    return Ok(json!({"instance_id": id, "destination": i.node}));
                }
                let target = db::get_node(&m.to)
                    .await
                    .map_err(db_err)?
                    .ok_or_else(|| format!("node {} was removed", m.to))?;
                let plan = admission::development_plan(&m.state, &i, &target)
                    .await
                    .map_err(|e| JobError::coded(e.code, e.message))?;
                record_step(PLAN, &plan.input()).await?;
                plan
            }
        };
        // A resumed relocation starts the transfers it plans only now for the first time.
        run_part(planned, transfer::transfer(m.state.clone(), plan)).await
    })
    .await?;
    record_step(&done, &out).await?;
    Ok(())
}

/// The failure a relocation ends with when Instance `failed` did not move: the Instances still on the source remain
/// for a continuing request.
async fn incomplete(m: &Movement, moved: &[i64], failed: i64, error: JobError) -> JobError {
    let mut remaining = Vec::new();
    for &id in &m.instance_ids {
        if !moved.contains(&id)
            && idb::get(id)
                .await
                .ok()
                .flatten()
                .is_some_and(|i| i.node == m.from)
        {
            remaining.push(id);
        }
    }
    let failed_error = orbit_redact::redact_credentials(&error.to_string());
    JobError::coded(
        "role.relocate_incomplete",
        format_args!(
            "Instance {failed} did not move to {}: {failed_error}. The target keeps app-dev and the moved Instances; \
             relocate again to move the rest",
            m.to
        ),
    )
    .with_details(json!({
        "code": "role.relocate_incomplete",
        "moved_instance_ids": moved,
        "remaining_instance_ids": remaining,
        "failed_instance_id": failed,
        "failed_error": failed_error,
    }))
}

#[cfg(test)]
#[path = "app_dev_tests.rs"]
mod tests;
