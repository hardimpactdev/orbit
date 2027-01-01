//! Create an idle steering thread only after placement. The durable request precedes the
//! network call. The reply, filing and first silent owner event share the attempt fence.

use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Host, HostResult, Refusal};
use orbit_proto::rpc::{self, TaskOwnerThread, TaskOwnerThreadReply};
use uuid::Uuid;

use super::{Provisioned, WaitingView, fenced};
use crate::{
    database_error as db, orchestrator, owner, queue, roles,
    store::{self, Attempt, Row, sql},
    tasks,
};

enum Decision {
    Ready,
    Wait(WaitingView, bool),
    Call(TaskOwnerThread),
}

async fn check_owner(task: &Row) -> HostResult<Decision> {
    Ok(match owner::hold(task).await? {
        Some((message, freed)) => Decision::Wait(
            WaitingView {
                code: owner::BUSY,
                message,
            },
            freed.is_some(),
        ),
        None => Decision::Ready,
    })
}

async fn park(id: i64, code: &'static str, message: &str) -> HostResult<Decision> {
    let freed = store::park_start(id, code, message, Utc::now()).await?;
    tasks::publish(tasks::UPDATED, id).await?;
    Ok(Decision::Wait(
        WaitingView {
            code,
            message: message.to_owned(),
        },
        freed.is_some(),
    ))
}

async fn prepare(id: i64) -> HostResult<Decision> {
    let task = tasks::find(id).await?;
    if task.owner.is_some() {
        owner::forget_spawn(id).await?;
        return check_owner(&task).await;
    }
    let Some(config) = orchestrator::config().await? else {
        return park(
            id,
            orchestrator::UNCONFIGURED,
            "Set task-orchestrator:update or bind an owner with task:update.",
        )
        .await;
    };
    let environment_id = config.environment_id;
    sql(
        "INSERT INTO task_owner_spawns (task_id, environment_id, request_id, created_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (task_id) DO UPDATE SET environment_id = excluded.environment_id,
             request_id = excluded.request_id, created_at = excluded.created_at
         WHERE task_owner_spawns.environment_id <> excluded.environment_id",
    )?
    .bind(id)
    .bind(&environment_id)
    .bind(Uuid::new_v4().to_string())
    .bind(store::ts(Utc::now()))
    .statement()
    .await
    .map_err(db)?;
    let request_id = sql("SELECT request_id FROM task_owner_spawns WHERE task_id = ?1")?
        .bind(id)
        .scalar::<String>()
        .await
        .map_err(db)?
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| {
            Refusal::conflict(
                "tasks.invalid_owner_request",
                "Invalid owner thread request ID.",
            )
        })?;
    let title = task.title.replace(|c: char| c.is_ascii_control(), " ");
    let title: String = format!("{} · {}", task.key().await?, title.trim())
        .chars()
        .take(256)
        .collect();
    Ok(Decision::Call(TaskOwnerThread {
        instance_id: None,
        environment_id,
        request_id,
        title: title.trim_end().to_owned(),
        model: config.selection.turn_model(),
    }))
}

async fn settle(
    host: &dyn Host,
    id: i64,
    environment_id: String,
    reply: HostResult<TaskOwnerThreadReply>,
) -> HostResult<Decision> {
    let mut task = tasks::find(id).await?;
    if task.owner.is_some() {
        // An explicit claim wins even over an error from the old host.
        owner::forget_spawn(id).await?;
        return check_owner(&task).await;
    }
    match reply? {
        TaskOwnerThreadReply::Created { thread_id, .. } => {
            let now = Utc::now();
            host.file_owner_thread(&environment_id, &thread_id, task.project_id, now)
                .await?;
            task.owner = Some(owner::Owner {
                environment_id,
                thread_id,
            });
            store::save(&task, now).await?;
            owner::forget_spawn(id).await?;
            tasks::publish(tasks::UPDATED, id).await?;
            check_owner(&task).await
        }
        TaskOwnerThreadReply::Retryable { .. } => {
            park(
                id,
                orchestrator::UNAVAILABLE,
                "The orchestration host is unavailable. Orbit will retry automatically.",
            )
            .await
        }
        TaskOwnerThreadReply::Permanent { code, message } => {
            let code = match code.as_str() {
                rpc::THREAD_ARCHIVED => rpc::THREAD_ARCHIVED,
                rpc::ENVIRONMENT_MISSING => rpc::ENVIRONMENT_MISSING,
                rpc::TASK_MODEL_REFUSED => rpc::TASK_MODEL_REFUSED,
                rpc::TASK_EFFORT_REFUSED => rpc::TASK_EFFORT_REFUSED,
                "conn.environment_mismatch" => "conn.environment_mismatch",
                "conn.invalid_request" => "conn.invalid_request",
                _ => "tasks.owner_thread_refused",
            };
            Err(Refusal::conflict(
                code,
                format!("Cannot create the task owner thread ({code}). {message}").trim_end(),
            ))
        }
    }
}

async fn ensure(host: &dyn Host, id: i64, attempt: &Attempt) -> HostResult<Decision> {
    let decision = fenced(id, attempt, prepare(id)).await?;
    let Decision::Call(mut call) = decision else {
        return Ok(decision);
    };
    let environment = call.environment_id.clone();
    let reply = async {
        call.model.model =
            roles::concrete_model(host, &call.model.instance_id, &call.model.model).await?;
        host.task_owner_thread(call).await
    }
    .await;
    fenced(id, attempt, settle(host, id, environment, reply)).await
}

pub(super) async fn ensure_owner(
    host: &Arc<dyn Host>,
    task: &Row,
    attempt: &Attempt,
) -> HostResult<Option<Provisioned>> {
    if !task.mode.is_manual() {
        return Ok(None);
    }
    let id = task.id;
    match Box::pin(ensure(&**host, id, attempt)).await {
        Ok(Decision::Ready) => Ok(None),
        Ok(Decision::Wait(wait, freed)) => {
            if freed {
                queue::wake(host).await;
            }
            Ok(Some(Provisioned::Waiting(wait)))
        }
        Ok(Decision::Call(_)) => unreachable!("the owner call has been settled"),
        Err(error) if error.code == super::ATTEMPT_SUPERSEDED => Err(error),
        Err(error) => {
            // Commit cleanup separately: returning the refusal from settle rolled its transaction back.
            let freed = fenced(id, attempt, async {
                if error.code == rpc::THREAD_ARCHIVED {
                    owner::forget_spawn(id).await?;
                }
                Ok(store::drop_slot(id).await?)
            })
            .await?;
            if freed {
                queue::wake(host).await;
            }
            if error.status < 500 {
                return Ok(Some(Provisioned::Stopped(error)));
            }
            Err(error)
        }
    }
}

pub(super) const OWNER_REQUIRED: &str = "tasks.owner_required";

pub(super) fn require_owner(task: &Row) -> HostResult<()> {
    if task.mode.is_manual() && task.owner.is_none() {
        return Err(Refusal::conflict(
            OWNER_REQUIRED,
            "Bind an owner before running a manual task.",
        ));
    }
    Ok(())
}
