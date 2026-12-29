//! The one move of a Linux start off the node its copy failed on (`task_start_failovers`, `task/start`).
//!
//! A confirmed node or provisioning failure of the copy lets its start request take one other copy, on another node:
//!
//! 1. [`record`] keeps the failed node, before anything is removed.
//! 2. Core removes the failed copy. [`rolled_back`] records that in the transaction that queues the start again.
//! 3. The Linux FIFO queue admits the start as it admits any other, with the failed node excluded. [`claim`] spends the
//!    one attempt in core's own transaction, the one that records the other copy. So a claimed attempt had its copy, even
//!    when that copy is gone, and an unclaimed one never had any: a wait or a restart before admission spends nothing.
//!
//! The record belongs to one start request: an automatic retry of that request keeps it, and a new request [`clear`]s
//! it. After the start is bound or stops, it stays as evidence. Every write runs in the caller's transaction, behind the
//! attempt's fence, and commits before the step outside the database it describes, so a restart continues from it.

use chrono::Utc;
use orbit_extension::{CreateFailure, HostResult, Refusal};

use crate::store::{sql, ts};

/// Where a start's move off its failed node stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failover {
    /// The node the first copy failed on.
    pub node: String,
    /// That copy's failed `instance.create` Operation.
    pub operation: String,
    /// The confirmed cause.
    pub cause: String,
    /// Core removed the failed copy: the start may take its other one.
    pub rolled_back: bool,
    /// Core admitted that other copy. The start takes no further one, whatever became of it.
    pub claimed: bool,
}

impl Failover {
    /// The first failure, for an attention message.
    pub(crate) fn evidence(&self) -> String {
        format!(
            "The task's copy failed on node {} ({}, Operation {}).",
            self.node, self.cause, self.operation
        )
    }
}

pub(crate) async fn get(task: i64) -> HostResult<Option<Failover>> {
    sql(
        "SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node), operation_id, cause, rolled_back_at IS NOT NULL, claimed_at IS NOT NULL
         FROM task_start_failovers WHERE task_id = ?1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| -> laravel::Result<Failover> {
        Ok(Failover {
            node: row.try_get(0)?,
            operation: row.try_get(1)?,
            cause: row.try_get(2)?,
            rolled_back: row.try_get(3)?,
            claimed: row.try_get(4)?,
        })
    })
    .transpose()
    .map_err(crate::database_error)
}

/// The node `task`'s start must not go back to, once its failed copy there is gone.
pub(crate) async fn excluded_node(task: i64) -> HostResult<Option<String>> {
    Ok(get(task)
        .await?
        .filter(|failover| failover.rolled_back)
        .map(|failover| failover.node))
}

/// Keeps the confirmed `failure` of `task`'s first copy. A start that already moved keeps its record.
pub(crate) async fn record(task: i64, failure: &CreateFailure) -> HostResult<Failover> {
    sql("INSERT INTO task_start_failovers (task_id, node, operation_id, cause, failed_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, ?5)
         ON CONFLICT (task_id) DO UPDATE SET node = excluded.node, operation_id = excluded.operation_id,
             cause = excluded.cause, failed_at = excluded.failed_at
         WHERE rolled_back_at IS NULL")?
    .bind(task)
    .bind(&failure.node)
    .bind(failure.operation.to_string())
    .bind(&failure.cause)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(crate::database_error)?;
    get(task).await?.ok_or_else(crate::lifecycle::superseded)
}

/// Core removed the failed copy.
pub(crate) async fn rolled_back(task: i64) -> HostResult<()> {
    sql("UPDATE task_start_failovers SET rolled_back_at = COALESCE(rolled_back_at, ?2) WHERE task_id = ?1")?
        .bind(task)
        .bind(ts(Utc::now()))
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Spends the start's one other attempt, in the transaction that admits its copy. An attempt spent before refuses, and
/// takes the admission with it.
pub(crate) async fn claim(task: i64) -> HostResult<()> {
    let claimed = sql("UPDATE task_start_failovers SET claimed_at = ?2
         WHERE task_id = ?1 AND rolled_back_at IS NOT NULL AND claimed_at IS NULL")?
    .bind(task)
    .bind(ts(Utc::now()))
    .update()
    .await
    .map_err(crate::database_error)?;
    if claimed == 0 {
        return Err(Refusal::conflict(
            crate::lifecycle::INSTANCE_FAILED,
            "The start already took its one other copy.",
        ));
    }
    Ok(())
}

/// Forgets the move of an earlier start request.
pub(crate) async fn clear(task: i64) -> HostResult<()> {
    sql("DELETE FROM task_start_failovers WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}
