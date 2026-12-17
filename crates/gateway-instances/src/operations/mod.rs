pub use orbit_gateway_core::operations::*;
use serde_json::Value;
pub mod auto_deploy;
pub mod deployments;
pub mod instances;
pub mod production;
pub mod replicas;
pub mod transfer;
pub use orbit_gateway_processes::operations::processes;
pub use orbit_gateway_schedules::operations::schedules;

/// Rebuilds the Instance jobs which keep their order IDs after Gateway restart.
pub fn resumable(state: &crate::AppState, op: &crate::db::Operation) -> Option<Job> {
    let s = state.clone();
    let int = |key: &str| op.input[key].as_i64();
    Some(match op.kind.as_str() {
        instances::CREATE => {
            let databases: Vec<instances::AttachDatabase> = match op.input.get("databases") {
                None | Some(Value::Null) => Vec::new(),
                Some(v) => serde_json::from_value(v.clone()).ok()?,
            };
            let files = match op.input.get("agent_home_files") {
                None | Some(Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v.clone()).ok()?),
            };
            Box::pin(instances::create(
                s,
                int("instance_id")?,
                op.input
                    .get("seed_archive")
                    .filter(|v| !v.is_null())
                    .cloned(),
                databases,
                files,
            ))
        }
        instances::DEPLOY => Box::pin(instances::deploy(
            s,
            int("instance_id")?,
            op.input["commit"].as_str().map(str::to_owned),
            op.input["origin"]
                .as_str()
                .unwrap_or(crate::db::deployments::origin::MANUAL)
                .to_owned(),
        )),
        // A task instance's freeze-only sleep resumes, so the Instance stays held until the node's answer is recorded: a
        // step that comes after the restart goes through the wake. The node answers the same order from its journal.
        power::SLEEP if op.input["freeze_only"] == true => {
            Box::pin(power::sleep_frozen(s, int("instance_id")?))
        }
        transfer::TRANSFER => {
            let plan = transfer::Plan::from_input(&op.input)?;
            Box::pin(async move { transfer::transfer(s, plan).await })
        }
        _ => return None,
    })
}
