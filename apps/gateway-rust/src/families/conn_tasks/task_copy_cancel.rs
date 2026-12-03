//! TaskEnd's transactional cancellation record for an owned copy.
//! The caller holds the task execution lock and has checked the review and workspace
//! evidence before entry. The existing terminal projection follows the child receipt
//! through result.destroy_operation_id.

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use super::instance_admission::{CopyOwner, InstanceAdmission, destroy_copy};

pub struct CopyCancellation<'a> {
    pub owner: CopyOwner,
    pub instance: i64,
    pub node: i64,
    pub caller: &'a str,
    pub request_id: Option<&'a str>,
    pub key: &'a str,
    pub fingerprint: &'a str,
    pub workspace: &'a Value,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Cancellation {
    Admitted { operation: i64, destroy: i64 },
    Replay { operation: i64 },
    IdempotencyConflict,
    Busy { operation: Option<i64> },
}

impl CopyCancellation<'_> {
    pub async fn record(
        &self,
        tx: &mut AnyTransaction<'_>,
        instance_admission: &impl InstanceAdmission,
    ) -> laravel::Result<Cancellation> {
        // Acquire the writer before rechecking replay, so a concurrent retry gets the
        // original parent even when its child has already removed the copy.
        tx.query("update tasks set id=id where 0")
            .statement()
            .await?;
        if let Some((id, fingerprint)) = tx
            .query(
                "select id, idempotency_fingerprint from operations
                    where kind='tasks.cancel' and idempotency_key=?
                 union all select operation_id, fingerprint from operation_idempotency_aliases
                    where kind='tasks.cancel' and key=? limit 1",
            )
            .bind(self.key)
            .bind(self.key)
            .select_one_as::<(i64, Option<String>)>()
            .await?
        {
            return Ok(if fingerprint.as_deref() == Some(self.fingerprint) {
                Cancellation::Replay { operation: id }
            } else {
                Cancellation::IdempotencyConflict
            });
        }
        let lock = format!("task_group:{}", self.owner.task);
        if let Some(id) = tx
            .query("select id from operations where lock_key=?")
            .bind(&lock)
            .scalar::<i64>()
            .await?
        {
            return Ok(Cancellation::Busy {
                operation: Some(id),
            });
        }
        if let Some((destroy,)) = tx
            .query(
                "select json_extract(result,'$.destroy_operation_id') from operations
                 where kind in ('tasks.cancel','tasks.maintenance_finish')
                   and target_type='task_group' and target_id=?
                   and status not in ('succeeded','failed','cancelled','interrupted')
                 order by id limit 1",
            )
            .bind(self.owner.task)
            .select_one_as::<(Option<i64>,)>()
            .await?
        {
            return Ok(Cancellation::Busy { operation: destroy });
        }
        if let Some(id) = tx
            .query(
                "select id from operations where target_type='instance' and target_id=?
                   and kind!='instance.fleet' and status not in ('succeeded','failed','cancelled','interrupted')
                 order by id limit 1",
            )
            .bind(self.instance)
            .scalar::<i64>()
            .await?
        {
            return Ok(Cancellation::Busy { operation: Some(id) });
        }
        let mut pair = tx.begin().await?;
        match self.record_pair(&mut pair, instance_admission, &lock).await {
            Ok(admission) => {
                pair.commit().await?;
                Ok(admission)
            }
            Err(error) => {
                pair.rollback().await?;
                Err(error)
            }
        }
    }

    async fn record_pair(
        &self,
        tx: &mut AnyTransaction<'_>,
        admission: &impl InstanceAdmission,
        lock: &str,
    ) -> laravel::Result<Cancellation> {
        let input =
            json!({"group_id":self.owner.task,"instance_id":self.instance,"task_vm_id":null});
        let now = crate::engine::now();
        let id = tx
            .query(
                "insert into operations
                    (operation_version, child_versions, kind, target_type, target_id, node_id,
                      lock_key, input, state, status, sequence, attempts, triggered_by, request_id,
                      idempotency_key, idempotency_fingerprint, created_at, updated_at)
                 values (1,'[]','tasks.cancel','task_group',?,?,?,?,'[]','queued',1,0,?,?,?,?,?,?)
                 returning id",
            )
            .bind(self.owner.task)
            .bind(self.node)
            .bind(lock)
            .bind(input.to_string())
            .bind(self.caller)
            .bind(self.request_id)
            .bind(self.key)
            .bind(self.fingerprint)
            .bind(&now)
            .bind(&now)
            .insert_returning_id()
            .await?
            .ok_or_else(|| crate::engine::fail("tasks.cancel.operation_missing"))?;
        crate::firewall_notices::operation(tx, id, true, true).await?;
        // PHP relates the destroy through the result, with the cancel key suspended.
        let destroy = destroy_copy(tx, admission, self.owner, self.instance, None).await?;
        let result = json!({
            "group_id":self.owner.task, "instance_id":self.instance, "workspace":self.workspace,
            "destroy_operation_id":destroy,
        });
        let mut state = json!({"swamp_start": {"key": format!("operation:{id}"), "workflow": "operation-task-cancel"}});
        if crate::broadcast_stage::enabled() {
            state["swamp_start"]["broadcast"] = json!("rust");
        }
        tx.query(
            "update operations set status='running',sequence=2,result=?,state=?,started_at=?,
                updated_at=?,lock_key=null where id=?",
        )
        .bind(result.to_string())
        .bind(state.to_string())
        .bind(&now)
        .bind(&now)
        .bind(id)
        .statement()
        .await?;
        crate::firewall_notices::operation(tx, id, false, true).await?;
        Ok(Cancellation::Admitted {
            operation: id,
            destroy,
        })
    }
}
