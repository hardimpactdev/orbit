//! TaskEnd's transactional cancellation record for an owned copy.
//! The caller holds the task execution lock and has checked the review and workspace
//! evidence before entry. The existing terminal projection follows the child receipt
//! through result.destroy_operation_id.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

use super::instance_admission::{CopyOwner, InstanceAdmission, destroy_copy, ensure_owned_copy};

/// Capture the work evidence before acquiring the Task execution lock.
pub async fn workspace(group: i64, instance: i64) -> laravel::Result<Value> {
    let store = crate::activity_http::gateway_db()?;
    let published = store.query(
        "select json_extract(result,'$.commit') from operations
         where kind='tasks.publish' and target_type='task_group' and target_id=? and status='succeeded'
           and json_type(result,'$.commit')='text'
         group by json_extract(result,'$.commit') order by min(id)")
        .bind(group).select_as::<(String,)>().await?
        .into_iter().map(|(commit,)| commit).collect::<Vec<_>>();
    let read = super::super::instance::workspace_read::read(instance, &published).await?;
    let head_count = read["commits"]["head"].as_i64().unwrap_or_default();
    let mut work = None;
    if head_count > 0 {
        let last = store
            .query("select json_extract(result,'$.work') from operations where kind='tasks.sync'
                    and target_type='task_group' and target_id=? and status='succeeded' order by id desc limit 1")
            .bind(group).scalar::<Option<String>>().await?.flatten()
            .and_then(|value| serde_json::from_str::<Value>(&value).ok()).unwrap_or_default();
        work = match last["paths"]["count"].as_i64() {
            Some(count)
                if read["head_commit"].is_string()
                    && last["head"] == read["head_commit"]
                    && last["empty"].is_boolean() =>
            {
                (count > 0).then_some("work_not_on_default")
            }
            _ => Some("work_unread"),
        };
    }
    let unpushed = read["unpushed"]
        .as_i64()
        .map(|total| total - if work.is_none() { head_count } else { 0 });
    let clean = read["state"] == "dirty"
        && unpushed.unwrap_or_default()
            + read["uncommitted"].as_i64().unwrap_or_default()
            + read["stashes"]["count"].as_i64().unwrap_or_default()
            == 0;
    Ok(json!({
        "state":if clean {json!("clean")} else {read["state"].clone()},
        "reason":read["reason"],"read_at":read["read_at"],"head":read["head"],
        "commits":read["unpushed"],"unpushed":unpushed,
        "work":(head_count > 0).then_some(work.unwrap_or("on_default")),
        "uncommitted":read["uncommitted"],"modified":read["modified"]["count"],
        "untracked":read["untracked"]["count"],"stashes":read["stashes"]["count"],
    }))
}

pub fn discard_requested(body: &[u8]) -> Result<bool, Answer> {
    let fields = crate::public_http::strict_body(body, &["discard"], true)?;
    match fields.get("discard") {
        None => Ok(false),
        Some(Value::Bool(discard)) => Ok(*discard),
        _ => Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"discard":["The discard field must be true or false."]}),
        )),
    }
}

/// Evaluate the saved workspace read before asking any holder to stop.
pub fn refuse_discard(workspace: &Value, discard: bool) -> Option<Answer> {
    if discard || workspace["state"] == "clean" {
        return None;
    }
    if workspace["state"] == "dirty" {
        const KEYS: &[&str] = &[
            "head",
            "commits",
            "unpushed",
            "work",
            "uncommitted",
            "modified",
            "untracked",
            "stashes",
        ];
        let details = workspace
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<serde_json::Map<_, _>>();
        return Some(error(
            StatusCode::CONFLICT,
            "tasks.copy_unpublished_work",
            "The task copy holds work that is not on the default branch or origin; publish it, run task:sync to read it again, or cancel with discard to destroy it.",
            Value::Object(details),
        ));
    }
    Some(error(
        StatusCode::CONFLICT,
        "tasks.copy_workspace_unknown",
        "The task copy's workspace cannot be read; cancel with discard to destroy it unread.",
        json!({"reason":workspace["reason"]}),
    ))
}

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
        self.record_with(tx, async |tx| {
            destroy_copy(tx, instance_admission, self.owner, self.instance, None).await
        })
        .await
    }

    #[allow(
        dead_code,
        reason = "The public cancel admission supplies the captured removal intent"
    )]
    pub(super) async fn record_native(
        &self,
        tx: &mut AnyTransaction<'_>,
        intent: &Value,
    ) -> laravel::Result<Cancellation> {
        self.record_with(tx, async |tx| {
            ensure_owned_copy(tx, self.owner, self.instance).await?;
            if intent["instance_id"] != self.instance || intent["node_id"] != self.node {
                return Err(crate::engine::fail("tasks.workspace_ownership_refused"));
            }
            let retained = super::task_copy_removal::retained_intent(
                tx,
                self.instance,
                self.node,
                self.owner.project,
            )
            .await?;
            super::super::instance::admission::record_native_destroy(
                tx,
                retained.as_ref().unwrap_or(intent),
                self.caller,
                self.request_id,
            )
            .await
        })
        .await
    }

    async fn record_with(
        &self,
        tx: &mut AnyTransaction<'_>,
        destroy: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<i64>,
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
        match self.record_pair(&mut pair, destroy, &lock).await {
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
        destroy: impl AsyncFnOnce(&mut AnyTransaction<'_>) -> laravel::Result<i64>,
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
        let destroy = destroy(tx).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_requires_a_literal_boolean_in_the_public_body() {
        for body in [b"".as_slice(), b"[]", b"{}", br#"{"discard":false}"#] {
            assert!(!discard_requested(body).unwrap());
        }
        assert!(discard_requested(br#"{"discard":true}"#).unwrap());
        for body in [
            br#"{"discard":"true"}"#.as_slice(),
            br#"{"discard":1}"#,
            br#"{"discard":null}"#,
            br#"{"discard":true,"discard":false}"#,
            br#"{"scope":"copy"}"#,
        ] {
            assert_eq!(
                discard_requested(body).unwrap_err().0,
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
    }

    #[test]
    fn protects_dirty_and_unread_work_without_discard() {
        let dirty = json!({"state":"dirty","head":"task-2","untracked":3,"read_at":"ignored"});
        let (_, reply, _) = refuse_discard(&dirty, false).unwrap();
        assert_eq!(reply["error"]["code"], "tasks.copy_unpublished_work");
        assert_eq!(
            reply["error"]["details"],
            json!({"head":"task-2","untracked":3})
        );
        let unknown = json!({"state":"unknown","reason":"stopped"});
        let (_, reply, _) = refuse_discard(&unknown, false).unwrap();
        assert_eq!(reply["error"]["code"], "tasks.copy_workspace_unknown");
        assert_eq!(reply["error"]["details"], json!({"reason":"stopped"}));
        assert!(refuse_discard(&dirty, true).is_none());
        assert!(refuse_discard(&unknown, true).is_none());
        assert!(refuse_discard(&json!({"state":"clean"}), false).is_none());
    }
}
