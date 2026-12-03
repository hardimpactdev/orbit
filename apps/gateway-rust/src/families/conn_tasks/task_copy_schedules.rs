//! Stop native Schedule triggers before admitting removal of the owning copy.

use laravel::axum::http::StatusCode;
use serde_json::json;

use crate::{
    activity_http::{Answer, error, gateway_db},
    swamp_schedule,
};

const UNAVAILABLE: &str = "swamp.schedule_publish_unavailable";

#[derive(laravel::db::FromRow)]
struct Schedule {
    id: String,
    runtime_owner: Option<String>,
    swamp_workflow_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    RemoveTrigger,
    DeleteWorkflow,
    DeleteCommand,
}

/// Called after replication-slot preflight and before the removal write transaction.
pub async fn cleanup(instance: i64) -> laravel::Result<Option<Answer>> {
    let Ok(worker) = laravel::resolve::<swamp_schedule::Worker>().await else {
        return Ok(Some(unavailable("The Schedule runtime is unavailable.")));
    };
    cleanup_with(instance, |action, id| {
        let worker = &worker;
        async move {
            match action {
                Action::RemoveTrigger => worker.remove_trigger(&id).await,
                Action::DeleteWorkflow => worker.delete_workflow(&id).await,
                Action::DeleteCommand => worker.delete_command(&id).await,
            }
        }
    })
    .await
}

async fn cleanup_with<F: Future<Output = bool>>(
    instance: i64,
    invoke: impl Fn(Action, String) -> F,
) -> laravel::Result<Option<Answer>> {
    let store = gateway_db()?;
    let schedules = store
        .query(
            "select id, runtime_owner, swamp_workflow_id from schedules
                where target_type='instance' and target_id=? and trigger='swamp' order by id",
        )
        .bind(instance)
        .select_as::<Schedule>()
        .await?;
    for schedule in schedules {
        if schedule.runtime_owner.as_deref() == Some("rust_schedule_v1") {
            return Ok(Some(unavailable("The Schedule runtime is unavailable.")));
        }
        let changed = store.query(
            "update schedules set status='removing',failed_step=null,error_code=null,updated_at=?
             where id=? and target_type='instance' and target_id=? and trigger='swamp'
              and runtime_owner is ? and swamp_workflow_id is ?")
            .bind(crate::engine::now()).bind(&schedule.id).bind(instance)
            .bind(&schedule.runtime_owner).bind(&schedule.swamp_workflow_id)
            .statement().await?;
        if changed.rows_affected() != 1 {
            return Ok(Some(unavailable("The Schedule runtime is unavailable.")));
        }

        let id = schedule.id.as_str();
        let confirmed = invoke(Action::RemoveTrigger, id.to_owned()).await
            && (schedule.swamp_workflow_id.is_none()
                || invoke(Action::DeleteWorkflow, id.to_owned()).await)
            && invoke(Action::DeleteCommand, id.to_owned()).await;
        if !confirmed {
            store.query("update schedules set failed_step='remove',error_code=?,updated_at=?
                         where id=? and status='removing' and target_type='instance' and target_id=?")
                .bind(UNAVAILABLE).bind(crate::engine::now()).bind(id).bind(instance)
                .statement().await?;
            return Ok(Some(unavailable(
                "Swamp did not confirm the Schedule workflow change.",
            )));
        }
    }
    Ok(None)
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        UNAVAILABLE,
        message,
        json!([]),
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[tokio::test]
    async fn cleanup_marks_failure_and_retries_in_stock_order() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table schedules (id text primary key, target_type text, target_id integer,
                    trigger text, runtime_owner text, swamp_workflow_id text, status text,
                    failed_step text, error_code text, updated_at text)",
                "insert into schedules values
                    ('a','instance',41,'swamp',null,'workflow','active',null,null,null),
                    ('b','instance',41,'swamp',null,null,'active',null,null,null),
                    ('c','instance',41,'node',null,null,'active',null,null,null),
                    ('d','instance',42,'swamp',null,'workflow','active',null,null,null)",
            ] {
                db.query(sql).statement().await?;
            }

            let calls = RefCell::new(Vec::new());
            assert_eq!(cleanup(41).await?.unwrap().2, Some(UNAVAILABLE));
            assert_eq!(
                db.query("select count(*) from schedules where status='active'")
                    .scalar::<i64>()
                    .await?,
                Some(4)
            );
            let failed = cleanup_with(41, |action, id| {
                calls.borrow_mut().push((action, id));
                std::future::ready(action != Action::DeleteWorkflow)
            })
            .await?
            .unwrap();
            assert_eq!(failed.2, Some(UNAVAILABLE));
            assert_eq!(
                *calls.borrow(),
                vec![
                    (Action::RemoveTrigger, "a".into()),
                    (Action::DeleteWorkflow, "a".into()),
                ]
            );
            assert_eq!(
                db.query("select failed_step from schedules where id='a'")
                    .scalar::<String>()
                    .await?
                    .as_deref(),
                Some("remove")
            );

            calls.borrow_mut().clear();
            let refusal = cleanup_with(41, |action, id| {
                calls.borrow_mut().push((action, id));
                std::future::ready(true)
            })
            .await?;
            assert!(refusal.is_none());
            assert_eq!(
                *calls.borrow(),
                vec![
                    (Action::RemoveTrigger, "a".into()),
                    (Action::DeleteWorkflow, "a".into()),
                    (Action::DeleteCommand, "a".into()),
                    (Action::RemoveTrigger, "b".into()),
                    (Action::DeleteCommand, "b".into()),
                ]
            );
            assert_eq!(
                db.query(
                    "select count(*) from schedules where status='removing' and failed_step is null"
                )
                .scalar::<i64>()
                .await?,
                Some(2)
            );
            Ok(())
        })
        .await
    }
}
