use futures::future::BoxFuture;
use orbit_extension::{
    HostResult,
    task_groups::{ReadyTaskGroup, TaskGroups},
};

use crate::{model::TaskStatus, store, tasks};

pub(crate) struct Groups;

impl TaskGroups for Groups {
    fn create_ready(&self, project: i64, draft: ReadyTaskGroup) -> BoxFuture<'_, HostResult<i64>> {
        Box::pin(tasks::create_ready(project, draft))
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
}
