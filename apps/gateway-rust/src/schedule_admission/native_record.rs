//! Synchronously completed native Schedule Operations.

use laravel::db::AnyTransaction;
use serde_json::Value;

use crate::firewall_notices::committed_operation;

pub struct Completed<'a> {
    pub kind: &'a str,
    pub owner: &'a str,
    pub target: i64,
    pub node: i64,
    pub input: &'a Value,
    pub request: &'a str,
    pub key: Option<(&'a str, &'a str)>,
}

/// Record the completed native control under the admission writer.
/// Operation broadcasts are staged on the same connection as the record.
pub async fn stage(tx: &mut AnyTransaction<'_>, record: Completed<'_>) -> laravel::Result<i64> {
    let op = tx.query("insert into operations (operation_version,kind,target_type,target_id,node_id,
        input,state,child_versions,status,sequence,attempts,triggered_by,request_id,
        idempotency_key,idempotency_fingerprint,created_at,updated_at)
        values (1,?,?,?,?,?,'[]','[]','queued',1,0,'operator',?,?,?,datetime('now'),datetime('now')) returning id")
        .bind(record.kind).bind(record.owner).bind(record.target).bind(record.node)
        .bind(record.input.to_string()).bind(record.request)
        .bind(record.key.map(|(key, _)| key)).bind(record.key.map(|(_, fingerprint)| fingerprint))
        .insert_returning_id().await?.ok_or_else(|| laravel::abort_with(500, "Schedule control Operation missing"))?;
    committed_operation(tx, op, true, true).await?;
    let workflow = match record.kind {
        "schedule.create" => "operation-schedule-create",
        "schedule.destroy" => "operation-schedule-destroy",
        _ => "operation-schedule-control",
    };
    tx.query(
        "update operations set status='succeeded', sequence=2, result='{\"ready\":true}',
        state=json_object('swamp_start',json_object('key','operation:' || id,'workflow',?)),
        started_at=datetime('now'), finished_at=datetime('now') where id=?",
    )
    .bind(workflow)
    .bind(op)
    .statement()
    .await?;
    committed_operation(tx, op, false, true).await?;
    Ok(op)
}
