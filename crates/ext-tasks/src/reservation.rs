//! The one active task of a kind a Project holds at a time: today only the annotator, the task that works a Project's
//! annotation batches.
//!
//! The database enforces it. `task_project_reservations` has one row per `(project_id, kind)`, naming the owning task
//! and the batch whose acceptance created it:
//!
//! - [`accept`] takes the reservation in the transaction that creates the task. A batch that finds the Project free
//!   creates the task and its row together; the same batch accepted again answers that task (a retry of a lost reply);
//!   another batch finds the owner and is routed to it, creating nothing. When two acceptances race, the database lets
//!   one row in and the other's whole transaction, task included, rolls back.
//! - [`release`] gives the row back at the task's durable terminal transition: when the merge of its pull request is
//!   recorded ([`crate::merged`]), when `task:cancel` or `task:complete` can no longer be held (its unsaved-work check
//!   passed, before the Instance is removed, [`crate::lifecycle::close`]), and when the task's end is stored. It never
//!   waits for the task Instance to be removed. Every release names the
//!   owning task, so a delayed cleanup of an earlier task never clears the row of the task that followed it.

use chrono::Utc;
use orbit_extension::Refusal;

use crate::store::{self, sql, ts};

/// The longest batch ID a caller may choose.
const BATCH_MAX: usize = 200;

/// What a Project reserves one active task for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the annotation batch entry (8C-1b) accepts batches"
    )
)]
pub(crate) enum Kind {
    Annotator,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Annotator => "annotator",
        }
    }
}

/// How [`accept`] placed a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the annotation batch entry (8C-1b) accepts batches"
    )
)]
pub(crate) enum Acceptance {
    /// The Project was free: the batch created `task`, which now owns the reservation.
    Created { task: i64 },
    /// The same batch was accepted before and its task still owns the reservation.
    Replayed { task: i64 },
    /// Another batch's `task` owns the reservation; this batch created nothing and goes to that task.
    Owned { task: i64 },
}

/// The reservation of `(project, kind)`: its owning task and the batch that created it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the annotation batch entry (8C-1b) accepts batches"
    )
)]
pub(crate) struct Owner {
    pub task: i64,
    pub batch: String,
}

/// The reservation of `(project, kind)`, if a task holds it.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the annotation batch entry (8C-1b) accepts batches"
    )
)]
pub(crate) async fn owner(project: i64, kind: Kind) -> store::Result<Option<Owner>> {
    Ok(sql(
        "SELECT task_id, batch_id FROM task_project_reservations WHERE project_id = ?1 AND kind = ?2",
    )?
    .bind(project)
    .bind(kind.as_str())
    .select_one()
    .await?
    .map(|row| {
        Ok::<_, laravel::Error>(Owner {
            task: row.try_get(0)?,
            batch: row.try_get(1)?,
        })
    })
    .transpose()?)
}

/// Accepts annotation batch `batch` for `project` in one transaction. When the Project holds no reservation of `kind`,
/// `create` makes the task in the same transaction and the reservation names it; any refusal, from `create` or from a
/// reservation another acceptance took first, rolls the task back with it.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the annotation batch entry (8C-1b) accepts batches"
    )
)]
pub(crate) async fn accept<F, Fut>(
    project: i64,
    kind: Kind,
    batch: &str,
    create: F,
) -> Result<Acceptance, Refusal>
where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = Result<i64, Refusal>> + Send,
{
    let batch = batch.trim();
    if batch.is_empty() || batch.chars().count() > BATCH_MAX {
        return Err(crate::validation(format!(
            "batch_id: must hold 1 to {BATCH_MAX} characters"
        )));
    }
    crate::tasks::transaction(async move {
        if let Some(owner) = owner(project, kind).await? {
            return Ok(if owner.batch == batch {
                Acceptance::Replayed { task: owner.task }
            } else {
                Acceptance::Owned { task: owner.task }
            });
        }
        let task = create().await?;
        let taken = sql(
            "INSERT INTO task_project_reservations (project_id, kind, task_id, batch_id, acquired_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (project_id, kind) DO NOTHING",
        )
        .map_err(Refusal::from)?
        .bind(project)
        .bind(kind.as_str())
        .bind(task)
        .bind(batch)
        .bind(ts(Utc::now()))
        .update()
        .await
        .map_err(crate::database_error)?;
        if taken == 0 {
            // Another acceptance took the Project first; the task this one created goes back with the transaction.
            return Err(Refusal::conflict(
                "tasks.reservation_taken",
                "Another annotation batch for this Project was accepted at the same time. Retry to join its task.",
            ));
        }
        Ok(Acceptance::Created { task })
    })
    .await
}

/// Gives back every reservation `task` owns. A row another task owns stays. Returns how many rows went.
pub(crate) async fn release(task: i64) -> store::Result<u64> {
    Ok(
        sql("DELETE FROM task_project_reservations WHERE task_id = ?1")?
            .bind(task)
            .update()
            .await?,
    )
}

#[cfg(test)]
mod tests;
