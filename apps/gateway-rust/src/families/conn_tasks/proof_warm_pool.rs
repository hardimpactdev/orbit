//! Proof pool drain state and idle copy selection.

use laravel::db::AnyTransaction;
use serde::Serialize;

const DRAIN_KEY: &str = "proof.warm_pool_drained";

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct PoolState {
    pub drained: bool,
    pub warm_copies: Vec<i64>,
    pub proof_copies: Vec<i64>,
}

async fn drained(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    Ok(tx
        .query("select 1 from settings where scope_type='gateway' and scope_id=0 and key=? and value is not null")
        .bind(DRAIN_KEY)
        .scalar::<i64>()
        .await?
        .is_some())
}

pub async fn state(tx: &mut AnyTransaction<'_>) -> laravel::Result<PoolState> {
    let rows = tx
        .query(
            "select i.id, exists(select 1 from proof_warm_copies w where w.task_id=i.task_workspace_owner_id)
             from instances i where i.task_workspace_owner_id is not null
               and exists(select 1 from instance_runtimes r where r.instance_id=i.id and r.incus_project='orbit-instances-nested')
               and (exists(select 1 from proof_warm_copies w where w.task_id=i.task_workspace_owner_id)
                 or exists(select 1 from operations o where o.kind='proof.command' and o.target_type='task_group'
                     and o.target_id=i.task_workspace_owner_id))
             order by i.id",
        )
        .select_as::<(i64, bool)>()
        .await?;
    let mut result = PoolState {
        drained: drained(tx).await?,
        warm_copies: Vec::new(),
        proof_copies: Vec::new(),
    };
    for (instance, warm) in rows {
        if warm {
            result.warm_copies.push(instance);
        } else {
            result.proof_copies.push(instance);
        }
    }
    Ok(result)
}

/// Commit the drain before taking any host reads for copy cancellation. Each
/// returned row must be claimed again in its own transaction before it is dropped.
pub async fn begin_drain(tx: &mut AnyTransaction<'_>, at: &str) -> laravel::Result<Vec<(i64,)>> {
    let now = crate::engine::now();
    tx.query(
        "insert into settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
         values ('gateway',0,?,?,0,?,?)
         on conflict (scope_type,scope_id,key) do update set value=excluded.value,is_secret=0,updated_at=excluded.updated_at",
    ).bind(DRAIN_KEY).bind(at).bind(&now).bind(&now).statement().await?;
    tx.query("select id from proof_warm_copies where dropped_at is null order by id")
        .select_as()
        .await
}

/// A proof that took this copy already deleted the row. Otherwise the mark
/// excludes it from future takes, even if cancellation has to wait for its create.
pub async fn drop_copy(tx: &mut AnyTransaction<'_>, warm: i64) -> laravel::Result<Option<i64>> {
    let now = crate::engine::now();
    let row = tx
        .query("update proof_warm_copies set dropped_at=?, updated_at=? where id=? and dropped_at is null returning task_id")
        .bind(&now)
        .bind(&now)
        .bind(warm)
        .update_returning_as::<(i64,)>()
        .await?;
    let Some((group,)) = row else { return Ok(None) };
    tx.query("select id from tasks where id=? and parent_id is null and status<>'cancelled'")
        .bind(group)
        .scalar()
        .await
}
