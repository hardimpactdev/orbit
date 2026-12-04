//! Workspace removal for an already qualified Task completion.
//! The caller owns the completion checks and task lock, and holds a write
//! transaction across this recheck and Instance admission.

use laravel::db::AnyTransaction;

use super::instance_admission::{CopyOwner, InstanceAdmission, destroy_copy};

#[derive(Debug, Eq, PartialEq)]
pub enum WorkspaceRemoval {
    Gone,
    Waiting { operation: i64, copy: String },
    Unsupported,
}

pub async fn remove_workspace(
    tx: &mut AnyTransaction<'_>,
    admission: &impl InstanceAdmission,
    owner: CopyOwner,
) -> laravel::Result<WorkspaceRemoval> {
    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some((id, name, has_runtime)) = tx
        .query(
            "select i.id, i.name, exists(select 1 from instance_runtimes r where r.instance_id=i.id)
             from instances i where i.task_workspace_owner_id=? and project_id=?",
        )
        .bind(owner.task)
        .bind(owner.project)
        .select_one_as::<(i64, String, bool)>()
        .await?
    else {
        return Ok(WorkspaceRemoval::Gone);
    };
    if !has_runtime {
        return Ok(WorkspaceRemoval::Unsupported);
    }
    let live = tx
        .query(
            "select id from operations where kind='instance.destroy' and target_type='instance'
              and target_id=? and status not in ('succeeded','failed','cancelled','interrupted')
             order by id limit 1",
        )
        .bind(id)
        .scalar::<i64>()
        .await?;
    let operation = match live {
        Some(id) => id,
        None => destroy_copy(tx, admission, owner, id, None).await?,
    };
    Ok(WorkspaceRemoval::Waiting {
        operation,
        copy: name,
    })
}
