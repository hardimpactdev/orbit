use futures::future::BoxFuture;
use orbit_extension::{
    HostResult,
    task_groups::{PreparedInstance, ReadyTaskGroup, ScheduledTask, TaskEnd, TaskGroups},
};
use serde_json::{Map, Value};

use crate::{model::TaskStatus, scheduled, store, tasks};

pub(crate) struct Groups;

impl TaskGroups for Groups {
    fn create_ready(&self, project: i64, draft: ReadyTaskGroup) -> BoxFuture<'_, HostResult<i64>> {
        Box::pin(tasks::create_ready(project, draft))
    }

    fn create_ready_with_instance<'a>(
        &'a self,
        project: i64,
        run: &'a str,
        draft: ReadyTaskGroup,
        prepared: &'a PreparedInstance,
    ) -> BoxFuture<'a, HostResult<i64>> {
        Box::pin(scheduled::create_prepared(project, run, draft, prepared))
    }

    fn first_open<'a>(&'a self, ids: &'a [i64]) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(async move {
            for id in ids {
                if let Some(task) = store::get(*id).await?
                    && !tasks::status_of(&task)?.ended()
                {
                    return Ok(Some(*id));
                }
            }
            Ok(None)
        })
    }

    fn all_finished<'a>(&'a self, ids: &'a [i64]) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            for id in ids {
                let Some(task) = store::get(*id).await? else {
                    return Ok(false);
                };
                if task.parent_id.is_some()
                    || !matches!(
                        tasks::status_of(&task)?,
                        TaskStatus::Completed | TaskStatus::Cancelled
                    )
                {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    fn check_scheduled<'a>(
        &'a self,
        project: i64,
        fields: &'a Map<String, Value>,
    ) -> BoxFuture<'a, HostResult<ScheduledTask>> {
        Box::pin(scheduled::check(project, fields))
    }

    fn create_scheduled<'a>(
        &'a self,
        project: i64,
        run: &'a str,
        task: &'a ScheduledTask,
    ) -> BoxFuture<'a, HostResult<i64>> {
        Box::pin(scheduled::create(project, run, task))
    }

    fn scheduled<'a>(
        &'a self,
        project: i64,
        run: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>> {
        Box::pin(scheduled::find(project, run))
    }

    fn names_instance<'a>(
        &'a self,
        name: &'a str,
        instance: i64,
    ) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(scheduled::names_instance(name, instance))
    }

    fn ended(&self, task: i64) -> BoxFuture<'_, HostResult<Option<TaskEnd>>> {
        Box::pin(scheduled::ended(task))
    }
}
