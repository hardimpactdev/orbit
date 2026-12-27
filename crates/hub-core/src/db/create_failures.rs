//! The confirmed node and provisioning failures of task Instance creates (`instance_create_failures`).
//!
//! The Operation that failed keeps one public code and message, which cannot tell a broken node from a failed setup
//! step. This record keeps what the typed failure proved, once the create's rollback ended, so the tasks extension may
//! place the start on another node (`task/start`). No route or MCP tool has a field for it.

use orbit_proto::{ActionError, create_failure::confirmed_cause};
use uuid::Uuid;

use super::{Result, Status, instances, sql};

/// A confirmed node or provisioning failure of an Instance's latest create.
#[derive(Debug, Clone)]
pub struct CreateFailure {
    pub operation: super::Operation,
    /// The typed cause, such as `incus.operation_failed`.
    pub cause: String,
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
