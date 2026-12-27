//! The confirmed node and provisioning failures of task Instance creates (`instance_create_failures`).
//!
//! The Operation that failed keeps one public code and message, which cannot tell a broken node from a failed setup
//! step. This record keeps what the typed failure proved, once the create's rollback ended, so the tasks extension may
//! place the start on another node (`task/start`). No route or MCP tool has a field for it.

use orbit_proto::{ACTION_FAILED, ActionError};
use uuid::Uuid;

use super::{Result, Status, instances, sql};

/// The create phases that end before the Project's checkout. Nothing of the Project ran yet, so a failure is the node's.
const NODE_PHASES: [&str; 3] = ["container", "access", "address"];

/// The codes that prove the node could not provide the Instance. Any other code is no proof: a configuration refusal, a
/// setup step, a cancellation, or a timeout, whose outcome is unknown.
const CONFIRMED: [&str; 16] = [
    "incus.api_failed",
    "incus.idmap_unshift_failed",
    "incus.idmap_unshift_unsupported",
    "incus.operation_failed",
    "incus.pool_missing",
    "incus.project_missing",
    "incus.readback_mismatch",
    "incus.source_missing",
    "instance.clone_idmap_unshift_failed",
    "instance.default_seed_missing",
    "instance.default_seed_moved",
    "instance.default_seed_unpaired",
    "instance.host_unavailable",
    "instance.replica_invalid",
    "instance.runtime_unavailable",
    "node.offline",
];

/// A confirmed node or provisioning failure of an Instance's latest create.
#[derive(Debug, Clone)]
pub struct CreateFailure {
    pub operation: super::Operation,
    /// The typed cause, such as `incus.operation_failed` or `container`.
    pub cause: String,
}

/// The cause `error` confirms, if any: its code, the code an agent put before the text of an unclassified failure, or
/// the phase of one that has neither.
fn confirmed_cause(error: &ActionError) -> Option<&str> {
    let phase = error.phase();
    if phase.is_some_and(|phase| !NODE_PHASES.contains(&phase)) {
        return None;
    }
    let code = if error.code() == ACTION_FAILED {
        let phase = phase?;
        let text = error.message();
        let text = text
            .strip_prefix(phase)
            .and_then(|text| text.strip_prefix(": "))
            .unwrap_or(text);
        match text.split_once(": ").map(|(code, _)| code) {
            Some(code) if is_code(code) => code,
            _ => return Some(phase),
        }
    } else {
        error.code()
    };
    CONFIRMED.contains(&code).then_some(code)
}

/// Whether `text` is a machine-readable code (`family.reason`), not prose.
fn is_code(text: &str) -> bool {
    text.contains('.')
        && text.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Keeps what `error` confirms about restricted Linux Instance `instance`, whose create `operation` failed with it.
/// Call it only once the create's rollback ended. Any other Instance or error records nothing.
pub async fn record(instance: i64, operation: Uuid, error: &ActionError) -> Result<()> {
    let Some(cause) = confirmed_cause(error) else {
        return Ok(());
    };
    if !instances::restricted_guest(instance).await?
        || instances::vm_template(instance).await?.is_some()
    {
        return Ok(());
    }
    sql(
        "INSERT INTO instance_create_failures (instance_id, operation_id, cause) VALUES (?1, ?2, ?3)
         ON CONFLICT (instance_id) DO UPDATE SET operation_id = excluded.operation_id, cause = excluded.cause",
    )?
    .bind(instance)
    .bind(operation.to_string())
    .bind(cause)
    .statement()
    .await?;
    Ok(())
}

/// The confirmed failure of `instance`'s latest create, only while that create is the last word: the Instance is still
/// `failed` and no later create ran.
pub async fn latest(instance: i64) -> Result<Option<CreateFailure>> {
    let failed = instances::get(instance)
        .await?
        .is_some_and(|i| i.status == instances::status::FAILED);
    if !failed {
        return Ok(None);
    }
    let Some(operation) =
        super::latest_instance_operation(instance, crate::operations::instances::CREATE).await?
    else {
        return Ok(None);
    };
    if operation.status != Status::Failed {
        return Ok(None);
    }
    let cause: Option<String> = sql(
        "SELECT cause FROM instance_create_failures WHERE instance_id = ?1 AND operation_id = ?2",
    )?
    .bind(instance)
    .bind(operation.id.to_string())
    .scalar()
    .await?;
    Ok(cause.map(|cause| CreateFailure { operation, cause }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_typed_node_or_provisioning_failure_is_confirmed() {
        let plain = |phase: &str, text: &str| ActionError::from(text).in_phase(phase);
        for (error, cause) in [
            (
                ActionError::coded("incus.pool_missing", "no pool"),
                "incus.pool_missing",
            ),
            (
                ActionError::coded("instance.replica_invalid", "gone"),
                "instance.replica_invalid",
            ),
            (
                plain("container", "incus.operation_failed: no space"),
                "incus.operation_failed",
            ),
            (
                plain(
                    "container",
                    "systemd in c did not come up within 90s: offline",
                ),
                "container",
            ),
            (
                ActionError::from("container c got no IPv4 address within 60s")
                    .with_step("address"),
                "address",
            ),
        ] {
            assert_eq!(confirmed_cause(&error), Some(cause), "{error}");
        }
        for error in [
            // Generic, or unknown: no proof of anything.
            ActionError::from("the node said no"),
            ActionError::coded("operation.timed_out", "node dev did not answer"),
            ActionError::coded(orbit_proto::rpc::CANCELLED, "stopped"),
            ActionError::coded("instance.create_failed", "no"),
            plain("container", "incus.operation_timeout: still copying"),
            plain("container", "incus.operation_gone: unknown"),
            // Configuration and the Project's own work.
            ActionError::coded("params.steps", "bad step"),
            plain("container", "params.runtime.php: not pinned"),
            plain("checkout", "the origin has no branch main"),
            plain("steps", "incus.api_failed: step"),
            ActionError::coded("instance.setup_step_failed", "exit 1").in_phase("steps"),
            ActionError::coded("instance.host_unavailable", "no").in_phase("fleet"),
        ] {
            assert_eq!(confirmed_cause(&error), None, "{error}");
        }
    }
}
