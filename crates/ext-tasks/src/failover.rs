//! The one move of a Linux start off the node its copy failed on (`task_start_failovers`, `task/start`).
//!
//! A confirmed node or provisioning failure of the copy lets its start request take one other copy, on another node:
//!
//! 1. [`record`] keeps the failed node, before anything is removed.
//! 2. Core removes the failed copy. [`rolled_back`] records that in the transaction that queues the start again.
//! 3. The Linux FIFO queue admits the start as it admits any other, with the failed node excluded. [`claim`] takes the
//!    one attempt just before the start asks core for the copy; a start core makes wait gives it back ([`unclaim`]).
//!
//! The record belongs to one start request: an automatic retry of that request keeps it, and a new request [`clear`]s
//! it. After the start is bound or stops, it stays as evidence. Every write runs in the caller's transaction, behind the
//! attempt's fence, and commits before the step outside the database it describes, so a restart continues from it.

use chrono::Utc;
use orbit_extension::{CreateFailure, HostResult};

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
    sql("SELECT node, operation_id, cause, rolled_back_at IS NOT NULL FROM task_start_failovers WHERE task_id = ?1")?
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
         VALUES (?1, ?2, ?3, ?4, ?5)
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
    write(
        task,
        "UPDATE task_start_failovers SET rolled_back_at = COALESCE(rolled_back_at, ?2) WHERE task_id = ?1",
    )
    .await
}

/// Takes the start's one other attempt. Claiming it again is safe while core holds no copy under the start's reserved
/// name: core records a copy as it admits it, so the earlier claim never reached core.
pub(crate) async fn claim(task: i64) -> HostResult<()> {
    write(
        task,
        "UPDATE task_start_failovers SET claimed_at = ?2 WHERE task_id = ?1 AND rolled_back_at IS NOT NULL",
    )
    .await
}

async fn write(task: i64, statement: &'static str) -> HostResult<()> {
    sql(statement)?
        .bind(task)
        .bind(ts(Utc::now()))
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Gives the attempt back: core made the start wait and made no copy.
pub(crate) async fn unclaim(task: i64) -> HostResult<()> {
    run(
        task,
        "UPDATE task_start_failovers SET claimed_at = NULL WHERE task_id = ?1",
    )
    .await
}

/// Forgets the move of an earlier start request.
pub(crate) async fn clear(task: i64) -> HostResult<()> {
    run(task, "DELETE FROM task_start_failovers WHERE task_id = ?1").await
}

async fn run(task: i64, statement: &'static str) -> HostResult<()> {
    sql(statement)?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}
