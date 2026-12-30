//! Annotation batches that reach a Project whose annotator reservation ([`crate::reservation`]) a task already holds.
//!
//! [`arrive`] places every batch in one durable row of `task_annotation_batches`, keyed by the batch, so the same batch
//! accepted again answers its first placement. A batch that finds the Project free creates the task (`created`). A
//! later batch is held under the reserved task in the same transaction, then routed by that task's [`Stage`]:
//!
//! - [`Stage::Pending`] (`backlog` or `todo`): the batch waits, appended to the task's queue.
//! - [`Stage::Editing`] (its own turns still edit the task): it goes as one follow-up turn through the same
//!   admission as `task:turn`, under a request ID the batch keeps, so a replay is that turn again.
//! - [`Stage::Finishing`] (at work, being checked or reviewed, or waiting for a publication): it waits. Nothing touches
//!   the frozen candidate; the batch goes once the pull request is open, or with the next turn should review send the
//!   task back to editing.
//! - [`Stage::PullRequestOpen`]: it goes as a correction round on the open pull request, through the same
//!   approved-head checks as `task:request-changes`; while those refuse (a feedback, conflict or publication round),
//!   it waits.
//! - [`Stage::Ended`] (merged, cancelled or otherwise ended): the reservation goes, if that task still owns it, and the
//!   batch is accepted afresh.
//!
//! Held batches belong to the task that owns the reservation. A task that gives it back at its durable end before its
//! held batches went sends nothing more; the task that takes the Project next takes them over ([`Arrival::carried`]),
//! and a held batch sent again then is placed afresh rather than answering the task that ended.
//!
//! A held batch never depends on the request that brought it: [`drain`] runs at arrival and on the retries tick
//! ([`crate::retries::scheduled`]), and delivers whatever the task's stage now admits.

use std::fmt::Write as _;
use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Host, HostResult, Refusal};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::{
    SLUG, correction, database_error,
    model::TaskStatus,
    publish,
    reservation::{self, Acceptance, Kind},
    store::{self, Row},
    tasks, workflow,
};

/// The longest annotation text one batch may carry.
pub(crate) const ANNOTATIONS_MAX: usize = 12_000;
/// The longest text one delivery sends: below both `task:turn`'s prompt and `task:request-changes`' feedback limits.
const DELIVERY_MAX: usize = 14_000;

/// Where the reserved task is, as late annotations see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    Pending,
    Editing,
    Finishing,
    PullRequestOpen,
    Ended,
}

/// Where a batch went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// The batch created the task.
    Created,
    /// The batch waits in the task's queue.
    Held,
    /// The batch went as a follow-up turn of the edit loop.
    Turn,
    /// The batch went as a correction round on the open pull request.
    Correction,
}

impl Route {
    fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Held => "held",
            Self::Turn => "turn",
            Self::Correction => "correction",
        }
    }

    fn parse(text: &str) -> laravel::Result<Self> {
        Ok(match text {
            "created" => Self::Created,
            "held" => Self::Held,
            "turn" => Self::Turn,
            "correction" => Self::Correction,
            _ => return Err(laravel::Error::msg("annotation batch route")),
        })
    }
}

/// How [`arrive`] placed a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Arrival {
    pub task: i64,
    pub route: Route,
    /// The task's stage when the batch arrived; `None` for a batch that created its task.
    pub stage: Option<Stage>,
    /// The same batch was placed before; nothing new was recorded.
    pub replayed: bool,
    /// Batches a task that ended before they went had held, now held by `task` as its own late batches, oldest first.
    /// They go by `task`'s stage like any late batch.
    pub carried: Vec<String>,
}

/// Whether an annotation batch created `task`: such a task edits in turns of its own until `task:finish`.
pub(crate) async fn created_task(task: i64) -> HostResult<bool> {
    Ok(store::sql(
        "SELECT EXISTS (SELECT 1 FROM task_annotation_batches WHERE task_id = ?1 AND route = 'created')",
    )?
    .bind(task)
    .scalar::<bool>()
    .await
    .map_err(database_error)?
    .unwrap_or(false))
}

/// Makes `task` one an annotation batch created, for a test of its edit loop.
#[cfg(test)]
pub(crate) async fn created_for_test(task: i64) {
    let project = tasks::find(task).await.unwrap().project_id;
    let batch = format!("batch-of-{task}");
    record(
        project,
        Kind::Annotator,
        &batch,
        task,
        None,
        "",
        Route::Created,
    )
    .await
    .unwrap();
}

/// The reserved task's stage.
pub(crate) async fn stage(task: &Row) -> HostResult<Stage> {
    let status = tasks::status_of(task)?;
    if status.ended() || task.ended_at.is_some() || task.merged_at.is_some() {
        return Ok(Stage::Ended);
    }
    if matches!(status, TaskStatus::Backlog | TaskStatus::Todo) {
        return Ok(Stage::Pending);
    }
    if workflow::interactive_editing(task.id).await? {
        return Ok(Stage::Editing);
    }
    if status == TaskStatus::WaitingForReview && publish::pull_request(task.id).await?.is_some() {
        return Ok(Stage::PullRequestOpen);
    }
    Ok(Stage::Finishing)
}

fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// A recorded batch: its task, route and text digest.
struct Placed {
    task: i64,
    route: Route,
    sha256: String,
}

async fn placed(project: i64, kind: Kind, batch: &str) -> HostResult<Option<Placed>> {
    store::sql(
        "SELECT task_id, route, annotations_sha256 FROM task_annotation_batches
         WHERE project_id = ?1 AND kind = ?2 AND batch_id = ?3",
    )?
    .bind(project)
    .bind(kind.as_str())
    .bind(batch)
    .select_one()
    .await
    .map_err(database_error)?
    .map(|row| {
        Ok::<_, laravel::Error>(Placed {
            task: row.try_get(0)?,
            route: Route::parse(&row.try_get::<String>(1)?)?,
            sha256: row.try_get(2)?,
        })
    })
    .transpose()
    .map_err(database_error)
}

/// Records `batch` under `task`. A batch recorded first keeps its row.
async fn record(
    project: i64,
    kind: Kind,
    batch: &str,
    task: i64,
    annotations: Option<&str>,
    digest: &str,
    route: Route,
) -> HostResult<()> {
    store::sql(
        "INSERT INTO task_annotation_batches
             (project_id, kind, batch_id, task_id, annotations, annotations_sha256, route, received_at, delivered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CASE WHEN ?7 = 'created' THEN ?8 END)
         ON CONFLICT (project_id, kind, batch_id) DO NOTHING",
    )?
    .bind(project)
    .bind(kind.as_str())
    .bind(batch)
    .bind(task)
    .bind(annotations)
    .bind(digest)
    .bind(route.as_str())
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

fn idempotency_conflict() -> Refusal {
    Refusal::conflict(
        "tasks.idempotency_conflict",
        "This batch_id was already accepted with different annotations.",
    )
}

/// The answer to a batch recorded before, whatever happened to its task since.
fn replay(found: &Placed, digest: &str) -> HostResult<Arrival> {
    if found.sha256 != digest {
        return Err(idempotency_conflict());
    }
    Ok(Arrival {
        task: found.task,
        route: found.route,
        stage: None,
        replayed: true,
        carried: Vec::new(),
    })
}

/// Accepts annotation batch `batch` with `annotations` for `project`'s annotator. When the Project holds no
/// reservation, `create` makes the task in the acceptance's transaction and the batch is recorded with it. Otherwise
/// the batch is held under the reserved task, or the reservation of an ended task goes and the batch is accepted
/// afresh, and the held batches go wherever the task's stage admits them.
pub(crate) async fn arrive<F, Fut>(
    host: &Arc<dyn Host>,
    project: i64,
    batch: &str,
    annotations: &str,
    create: F,
) -> HostResult<Arrival>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<i64, Refusal>> + Send,
{
    let kind = Kind::Annotator;
    let batch = batch.trim();
    if crate::trim_text(annotations).is_empty() {
        return Err(crate::validation("annotations: is required"));
    }
    if annotations.chars().count() > ANNOTATIONS_MAX {
        return Err(crate::validation(format!(
            "annotations: must hold at most {ANNOTATIONS_MAX} characters"
        )));
    }
    let digest = sha256(annotations);
    // A merged or ended owner gives the Project back once; the second pass meets a free Project or a live successor.
    for _ in 0..2 {
        let mut orphaned = false;
        if let Some(found) = placed(project, kind, batch).await? {
            if found.route != Route::Held || owns(found.task).await? {
                return replay(&found, &digest);
            }
            // The batch is still held by a task that gave the Project back (it merged, was cancelled or ended)
            // before the batch went: it is placed afresh below, with the Project's other orphaned batches.
            replay(&found, &digest)?;
            orphaned = true;
        }
        let digest = digest.as_str();
        let carried = std::sync::Mutex::new(Vec::new());
        let accepted = reservation::accept(project, kind, batch, || async {
            let task = create().await?;
            let mut moved = carry(project, kind, task).await?;
            if moved.iter().any(|held| held == batch) {
                // The orphaned batch itself created this task: it is the task's own, not a late batch.
                moved.retain(|held| held != batch);
                created(project, kind, batch, task).await?;
            } else {
                record(project, kind, batch, task, None, digest, Route::Created).await?;
            }
            *carried
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = moved;
            Ok(task)
        })
        .await?;
        let carried = carried
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let task = match accepted {
            Acceptance::Created { task } => {
                return Ok(Arrival {
                    task,
                    route: Route::Created,
                    stage: None,
                    replayed: false,
                    carried,
                });
            }
            Acceptance::Replayed { task } => {
                return Ok(Arrival {
                    task,
                    route: Route::Created,
                    stage: None,
                    replayed: true,
                    carried: Vec::new(),
                });
            }
            Acceptance::Owned { task } => task,
        };
        let row = tasks::find(task).await?;
        let stage = stage(&row).await?;
        if stage == Stage::Ended {
            // Its durable end gave the reservation back already, or a cut-off end did not: release it now, only if
            // this task still owns it, never a successor's.
            reservation::release(task).await?;
            continue;
        }
        let (replayed, carried) = tasks::transaction(async {
            // Batches a task that ended still held join the live owner first, the orphaned batch itself included.
            let carried = carry(project, kind, task).await?;
            // A concurrent arrival of the same batch recorded it first: answer that placement.
            if let Some(found) = placed(project, kind, batch).await? {
                replay(&found, digest)?;
                return Ok((!orphaned, carried));
            }
            record(
                project,
                kind,
                batch,
                task,
                Some(annotations),
                digest,
                Route::Held,
            )
            .await?;
            Ok((false, carried))
        })
        .await?;
        if let Err(error) = drain(host, task).await {
            tracing::warn!(task, code = error.code, "Held annotations stay held");
        }
        let found = placed(project, kind, batch).await?;
        return Ok(Arrival {
            task: found.as_ref().map_or(task, |found| found.task),
            route: found.map_or(Route::Held, |found| found.route),
            stage: Some(stage),
            replayed,
            carried: carried.into_iter().filter(|held| held != batch).collect(),
        });
    }
    Err(Refusal::conflict(
        "tasks.reservation_taken",
        "The Project's annotator task changed while the batch was accepted. Retry the batch.",
    ))
}

/// Whether `task` holds a Project reservation. Only that task's held batches go; a task that gave its reservation back
/// at its durable end, however long its teardown takes, holds none, and its batches wait for the next owner.
async fn owns(task: i64) -> HostResult<bool> {
    Ok(
        store::sql("SELECT EXISTS (SELECT 1 FROM task_project_reservations WHERE task_id = ?1)")?
            .bind(task)
            .scalar::<bool>()
            .await
            .map_err(database_error)?
            .unwrap_or(false),
    )
}

/// Moves the batches still held by tasks of `project` that no longer own its reservation (they merged, were cancelled
/// or ended before the batches went) to `task`, the task that holds the Project now, as late batches of its own, each
/// to go by its stage. A delivery the earlier task began is dropped: `task` sends them under its own request ID. Returns the moved batches, oldest first. Runs in the caller's
/// transaction.
async fn carry(project: i64, kind: Kind, task: i64) -> HostResult<Vec<String>> {
    macro_rules! orphaned {
        () => {
            "project_id = ?1 AND kind = ?2 AND route = 'held' AND task_id <> ?3
        AND NOT EXISTS (SELECT 1 FROM task_project_reservations r
            WHERE r.project_id = ?1 AND r.kind = ?2 AND r.task_id = task_annotation_batches.task_id)"
        };
    }
    let moved = store::sql(concat!(
        "SELECT batch_id FROM task_annotation_batches WHERE ",
        orphaned!(),
        " ORDER BY received_at, batch_id"
    ))?
    .bind(project)
    .bind(kind.as_str())
    .bind(task)
    .select()
    .await
    .map_err(database_error)?
    .iter()
    .map(|row| row.try_get(0))
    .collect::<laravel::Result<Vec<String>>>()
    .map_err(database_error)?;
    if !moved.is_empty() {
        store::sql(concat!(
            "UPDATE task_annotation_batches SET task_id = ?3, delivery_id = NULL WHERE ",
            orphaned!()
        ))?
        .bind(project)
        .bind(kind.as_str())
        .bind(task)
        .statement()
        .await
        .map_err(database_error)?;
    }
    Ok(moved)
}

/// Marks carried batch `batch` as the one that created `task`.
async fn created(project: i64, kind: Kind, batch: &str, task: i64) -> HostResult<()> {
    store::sql(
        "UPDATE task_annotation_batches SET route = 'created', annotations = NULL, delivery_id = NULL,
             delivered_at = ?5
         WHERE project_id = ?1 AND kind = ?2 AND batch_id = ?3 AND task_id = ?4",
    )?
    .bind(project)
    .bind(kind.as_str())
    .bind(batch)
    .bind(task)
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// One held batch of a delivery.
struct Held {
    batch: String,
    annotations: String,
}

/// The delivery `task`'s held batches go in next: the one an earlier attempt began, so a retry sends the same turn or
/// round, else a new one over the oldest held batches that fit. `None` when nothing is held.
async fn next_delivery(task: i64) -> HostResult<Option<(Uuid, Vec<Held>)>> {
    tasks::transaction(async {
        let begun = store::sql(
            "SELECT delivery_id FROM task_annotation_batches
             WHERE task_id = ?1 AND route = 'held' AND delivery_id IS NOT NULL
             ORDER BY received_at, batch_id LIMIT 1",
        )?
        .bind(task)
        .scalar::<String>()
        .await
        .map_err(database_error)?;
        let delivery = if let Some(text) = begun {
            Uuid::parse_str(&text)
                .map_err(|_| database_error(laravel::Error::msg("annotation delivery id")))?
        } else {
            let rows = store::sql(
                "SELECT batch_id, annotations FROM task_annotation_batches
                 WHERE task_id = ?1 AND route = 'held' ORDER BY received_at, batch_id",
            )?
            .bind(task)
            .select()
            .await
            .map_err(database_error)?;
            if rows.is_empty() {
                return Ok(None);
            }
            let delivery = Uuid::now_v7();
            let mut size = 0;
            for row in &rows {
                let batch: String = row.try_get(0).map_err(database_error)?;
                let text: String = row.try_get(1).map_err(database_error)?;
                let length = text.chars().count() + batch.chars().count() + 64;
                if size > 0 && size + length > DELIVERY_MAX {
                    break;
                }
                size += length;
                store::sql(
                    "UPDATE task_annotation_batches SET delivery_id = ?2
                     WHERE task_id = ?1 AND batch_id = ?3 AND route = 'held'",
                )?
                .bind(task)
                .bind(delivery.to_string())
                .bind(&batch)
                .statement()
                .await
                .map_err(database_error)?;
            }
            delivery
        };
        let held = store::sql(
            "SELECT batch_id, annotations FROM task_annotation_batches
             WHERE task_id = ?1 AND delivery_id = ?2 AND route = 'held' ORDER BY received_at, batch_id",
        )?
        .bind(task)
        .bind(delivery.to_string())
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| {
            Ok(Held {
                batch: row.try_get(0)?,
                annotations: row.try_get(1)?,
            })
        })
        .collect::<laravel::Result<Vec<_>>>()
        .map_err(database_error)?;
        Ok(Some((delivery, held)))
    })
    .await
}

/// The text a delivery sends: its batches in the order they arrived.
fn delivery_text(held: &[Held]) -> String {
    let mut text = String::from(
        "New annotations arrived for this task. Address each of them in the existing work.\n",
    );
    for batch in held {
        let _ = write!(
            text,
            "\n### Annotation batch `{}`\n\n{}\n",
            batch.batch,
            batch.annotations.trim()
        );
    }
    text
}

async fn delivered(task: i64, delivery: Uuid, route: Route) -> HostResult<()> {
    store::sql(
        "UPDATE task_annotation_batches SET route = ?3, delivered_at = ?4
         WHERE task_id = ?1 AND delivery_id = ?2 AND route = 'held'",
    )?
    .bind(task)
    .bind(delivery.to_string())
    .bind(route.as_str())
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Sends a delivery as a follow-up turn of the edit loop, through `task:turn`'s admission under the task lock. A turn the
/// task refuses now (busy, waking, waiting for input, or a dispatch Conn did not acknowledge) leaves the batches held
/// under the same request ID.
async fn send_turn(
    host: &Arc<dyn Host>,
    task: i64,
    delivery: Uuid,
    text: String,
) -> HostResult<bool> {
    let _lock = host.try_lock(SLUG, &task.to_string())?;
    let group = tasks::find(task).await?;
    if stage(&group).await? != Stage::Editing {
        return Ok(false);
    }
    let input = workflow::InteractiveTurnInput {
        prompt: text,
        request_id: Some(delivery),
    };
    workflow::check_interactive_turn(&**host, &group, &input).await?;
    workflow::interactive_turn(host, task, input).await?;
    Ok(true)
}

/// Sends a delivery as a correction round on the open pull request, through `task:request-changes`' approved-head
/// checks. An approval the checks do not offer now leaves the batches held.
async fn send_correction(
    host: &Arc<dyn Host>,
    task: i64,
    delivery: Uuid,
    text: String,
) -> HostResult<bool> {
    let group = tasks::find(task).await?;
    let Some(offer) = correction::offer(&**host, &group).await else {
        return Ok(false);
    };
    correction::request(
        Arc::clone(host),
        task,
        correction::Input {
            head_sha: offer.head_sha,
            feedback: text,
            request_id: delivery,
        },
    )
    .await?;
    Ok(true)
}

/// Delivers `task`'s held batches as far as its stage admits, oldest first. Returns how many deliveries went; whatever
/// the stage does not admit, or a refusal stops, stays held for the next drain.
pub(crate) async fn drain(host: &Arc<dyn Host>, task: i64) -> HostResult<usize> {
    let mut sent = 0;
    loop {
        // A task that gave the Project back sends nothing more; its batches go to the task that takes it next.
        if !owns(task).await? {
            return Ok(sent);
        }
        let group = tasks::find(task).await?;
        let route = match stage(&group).await? {
            Stage::Editing => Route::Turn,
            Stage::PullRequestOpen => Route::Correction,
            Stage::Pending | Stage::Finishing | Stage::Ended => return Ok(sent),
        };
        let Some((delivery, held)) = next_delivery(task).await? else {
            return Ok(sent);
        };
        let text = delivery_text(&held);
        let went = match route {
            Route::Turn => send_turn(host, task, delivery, text).await,
            _ => send_correction(host, task, delivery, text).await,
        };
        match went {
            Ok(true) => {
                tasks::transaction(delivered(task, delivery, route)).await?;
                sent += 1;
            }
            Ok(false) => return Ok(sent),
            Err(error) if error.status < 500 => {
                tracing::info!(
                    task,
                    code = error.code,
                    "Held annotations wait for the task"
                );
                return Ok(sent);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Drains every open task that holds annotations. A task another step holds keeps them for the next tick.
pub(crate) async fn drain_all(host: &Arc<dyn Host>) -> HostResult<()> {
    let held: Vec<i64> = store::sql(
        "SELECT DISTINCT b.task_id FROM task_annotation_batches b JOIN tasks t ON t.id = b.task_id
         WHERE b.route = 'held' AND t.ended_at IS NULL ORDER BY b.task_id",
    )?
    .select()
    .await
    .map_err(database_error)?
    .iter()
    .map(|row| row.try_get(0))
    .collect::<laravel::Result<_>>()
    .map_err(database_error)?;
    for task in held {
        if let Err(error) = drain(host, task).await {
            tracing::warn!(
                task,
                code = error.code,
                "Held annotations could not be drained"
            );
        }
    }
    Ok(())
}

/// The batches `task` still holds, oldest first.
pub(crate) async fn held(task: i64) -> HostResult<Vec<String>> {
    store::sql(
        "SELECT batch_id FROM task_annotation_batches WHERE task_id = ?1 AND route = 'held'
         ORDER BY received_at, batch_id",
    )?
    .bind(task)
    .select()
    .await
    .map_err(database_error)?
    .iter()
    .map(|row| row.try_get(0))
    .collect::<laravel::Result<_>>()
    .map_err(database_error)
}
