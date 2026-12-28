//! The `app-prod` playbook: moves the web release of every production Instance the source serves to the target, then
//! retires the source.
//!
//! Admission reads every production Instance placed on the source, as its web node or as its worker node
//! ([`idb::production_placed_on`]), and classifies each before the target prepares anything:
//!
//! - a single-node Instance on the source moves whole, with its Processes and Schedules;
//! - a split Instance whose web runs on the source and whose worker runs on a third node moves only its web release,
//!   and keeps its worker;
//! - a split Instance that would end with web and worker on one node (web on the source and worker on the target, or
//!   web on the target and worker on the source) refuses the whole relocation as `role.relocate_consolidation`;
//! - any other split Instance whose worker runs on the source refuses the whole relocation as
//!   `role.relocate_worker_host`: a transfer moves only a web release, so its worker would strand. Its `worker_node`
//!   never changes to let the source retire.
//!
//! Like `app-dev`, the target takes the role and commits its cutover before any Instance moves, and
//! [`Playbook::retire`] moves the Instances one at a time in id order, each production transfer
//! ([`crate::operations::transfer`]) in a step scope of its own (`i<id>`) with its recorded plan. A transfer that fails
//! stops the relocation as `role.relocate_incomplete`; a new request for the same source and target continues it. While
//! it runs, no production Instance lands on either node ([`crate::api::refuse_app_prod_relocation`]).

use futures::future::BoxFuture;
use orbit_hub_instances::api::instances::transfer as admission;
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, busy};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, instances as idb},
    operations::{
        self, JobError, JobResult, current_operation, db_err, in_step_scope, load_step,
        record_step, run_part, transfer,
    },
};

pub(super) struct AppProd;

/// The step a moved Instance records, outside its own scope, with its transfer's result.
fn moved_step(id: i64) -> String {
    format!("instance.{id}.moved")
}

/// The step the plan of an Instance's transfer records inside its scope, so a resumed transfer keeps its object name.
const PLAN: &str = "plan";

impl Playbook for AppProd {
    fn role(&self) -> &'static str {
        "app-prod"
    }

    fn continues(&self) -> bool {
        true
    }

    /// Records the source's movable production Instances as `instance_ids`, in id order, and their Routes as
    /// `route_ids`. Refuses before anything changes when an Instance cannot move.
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

/// How a production Instance placed on the source relates to the relocation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Web on the source, no worker: moves whole.
    Single,
    /// Web on the source, worker on a third node: moves its web release and keeps the worker.
    SplitWeb,
    /// Web and worker would share one node after the move.
    Consolidation,
    /// The worker runs on the source.
    WorkerHost,
}

/// Classifies production Instance `i`, placed on `source` as web or worker node, for a move to `target`.
pub(crate) fn placement(i: &idb::Instance, source: &str, target: &str) -> Placement {
    classify(&i.node, i.worker_node.as_deref(), source, target)
}

/// Classifies a production Instance with its web on `web` and its worker on `worker`.
fn classify(web: &str, worker: Option<&str>, source: &str, target: &str) -> Placement {
    match worker.filter(|w| *w != web) {
        Some(w) if (web == source && w == target) || (web == target && w == source) => {
            Placement::Consolidation
        }
        Some(w) if w == source => Placement::WorkerHost,
        Some(_) => Placement::SplitWeb,
        None => Placement::Single,
    }
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let (source, target) = (a.source.name.as_str(), a.target.name.as_str());
    let instances = idb::production_placed_on(source).await?;
    // Every placement is classified first, so a refused topology refuses before any other check.
    for i in &instances {
        match placement(i, source, target) {
            Placement::Consolidation => {
                return Err(ApiError::conflict(
                    "role.relocate_consolidation",
                    format!(
                        "production Instance {} would run its web and worker on node {target}; move its web release \
                         or change its worker node first",
                        i.id
                    ),
                ));
            }
            Placement::WorkerHost => {
                return Err(ApiError::conflict(
                    "role.relocate_worker_host",
                    format!(
                        "node {source} runs the worker of production Instance {}, whose web runs on node {}; a \
                         relocation moves only web releases",
                        i.id, i.node
                    ),
                ));
            }
            Placement::Single | Placement::SplitWeb => {}
        }
    }
    // A production Instance arriving on the source would land behind this inventory.
    if idb::incoming_production_transfer(source).await? {
        return Err(busy());
    }
    let mut instance_ids = Vec::with_capacity(instances.len());
    for i in &instances {
        if a.state
            .locks
            .held_by_other(&operations::instances::instance_key(i.id), None)
        {
            return Err(busy());
        }
        admission::check_production(a.state, i, target, admission::Stage::Preflight, None).await?;
        instance_ids.push(i.id);
    }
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

/// Moves one Instance's web release in its own step scope, or answers at once when it already moved.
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
                // The admission refused these; a placement that changed since refuses the same way.
                match placement(&i, &m.from, &m.to) {
                    Placement::Consolidation => {
                        return Err(JobError::coded(
                            "role.relocate_consolidation",
                            format_args!(
                                "production Instance {id} would run its web and worker on node {}",
                                m.to
                            ),
                        ));
                    }
                    Placement::WorkerHost => {
                        return Err(JobError::coded(
                            "role.relocate_worker_host",
                            format_args!(
                                "node {} runs the worker of production Instance {id}",
                                m.from
                            ),
                        ));
                    }
                    Placement::Single | Placement::SplitWeb => {}
                }
                let plan = admission::production_plan(&m.state, &i, &m.to, current_operation())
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
            "Instance {failed} did not move to {}: {failed_error}. The target keeps app-prod and the moved \
             Instances; relocate again to move the rest",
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
#[path = "app_prod_tests.rs"]
mod tests;
