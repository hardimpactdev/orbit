//! Persistence for the Proof pool's drain, claim, and refill operations.
//! Host reads and placement are done before refill, and the caller takes the Node
//! admission lock before entering its SQLite write transaction.

use laravel::db::AnyTransaction;
use serde::Serialize;

use super::instance_admission::{
    CopyOwner, CreatedCopy, InstanceAdmission, Reservation, bind_copy, stage_group,
};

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
pub async fn begin_drain(tx: &mut AnyTransaction<'_>, at: &str) -> laravel::Result<Vec<i64>> {
    let now = crate::engine::now();
    tx.query(
        "insert into settings (scope_type,scope_id,key,value,is_secret,created_at,updated_at)
         values ('gateway',0,?,?,0,?,?)
         on conflict (scope_type,scope_id,key) do update set value=excluded.value,is_secret=0,updated_at=excluded.updated_at",
    ).bind(DRAIN_KEY).bind(at).bind(&now).bind(&now).statement().await?;
    Ok(tx
        .query("select id from proof_warm_copies where dropped_at is null order by id")
        .select_as::<(i64,)>()
        .await?
        .into_iter()
        .map(|(id,)| id)
        .collect())
}

/// Return the task only if a running proof hasn't taken the warm row.
pub async fn claim_drop(tx: &mut AnyTransaction<'_>, warm: i64) -> laravel::Result<Option<i64>> {
    tx.query(
        "update proof_warm_copies set dropped_at=coalesce(dropped_at,?),updated_at=?
              where id=? returning task_id",
    )
    .bind(crate::engine::now())
    .bind(crate::engine::now())
    .bind(warm)
    .scalar::<i64>()
    .await
}

/// Clear the drain before the refill host reads, as the PHP resume does.
pub async fn begin_resume(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("delete from settings where scope_type='gateway' and scope_id=0 and key=?")
        .bind(DRAIN_KEY)
        .statement()
        .await?;
    Ok(())
}

pub struct QualifiedRefill<'a> {
    pub owner: CopyOwner,
    pub node: i64,
    pub seed_commit: &'a str,
    pub seed_taken_at: &'a str,
}

/// Bind a placed and qualified refill under the same writer as the drain flag.
/// The caller has already checked capacity, seed eligibility and pending proofs
/// while holding the Node admission lock and this same transaction.
pub async fn refill<A: InstanceAdmission>(
    tx: &mut AnyTransaction<'_>,
    admission: &A,
    slot: QualifiedRefill<'_>,
    prepared: A::PreparedCreate,
) -> laravel::Result<Option<CreatedCopy>> {
    tx.query("update proof_warm_copies set id=id where 0")
        .statement()
        .await?;
    if drained(tx).await? {
        return Ok(None);
    }
    let copy = bind_copy(tx, admission, slot.owner, Reservation::Todo, prepared).await?;
    let now = crate::engine::now();
    tx.query(
        "insert into proof_warm_copies (task_id,node_id,seed_commit,seed_taken_at,created_at,updated_at)
         values (?,?,?,?,?,?)",
    ).bind(slot.owner.task).bind(slot.node).bind(slot.seed_commit).bind(slot.seed_taken_at)
        .bind(&now).bind(&now).statement().await?;
    stage_group(tx, slot.owner.task, true).await?;
    Ok(Some(copy))
}

/// Admit the normal task cancellation of a claimed idle copy. The task execution
/// lock is held, and the workspace evidence was read before opening this transaction.
/// A failed destroy gets a distinct cancellation key, while repeats during the
/// same attempt replay the parent and leave its child in place.
pub async fn cancel_dropped_copy(
    tx: &mut AnyTransaction<'_>,
    admission: &impl InstanceAdmission,
    warm: i64,
    workspace: &serde_json::Value,
) -> laravel::Result<Option<super::task_copy_cancel::Cancellation>> {
    use sha2::{Digest as _, Sha256};

    tx.query("update tasks set id=id where 0")
        .statement()
        .await?;
    let Some((task, project, instance, node)) = tx
        .query(
            r"select t.id,t.project_id,i.id,i.node_id
             from proof_warm_copies w join tasks t on t.id=w.task_id
             join instances i on i.task_workspace_owner_id=t.id and i.id=t.taskable_id
             where w.id=? and w.dropped_at is not null and t.parent_id is null
                and t.status!='cancelled' and t.taskable_type in ('instance','App\Models\Instance')",
        )
        .bind(warm)
        .select_one_as::<(i64, i64, i64, i64)>()
        .await?
    else {
        return Ok(None);
    };
    let failed = tx
        .query(
            "select count(*) from operations where kind='instance.destroy'
               and target_type='instance' and target_id=? and status in ('failed','cancelled','interrupted')",
        )
        .bind(instance)
        .scalar::<i64>()
        .await?
        .unwrap_or_default();
    let mut key = format!("proof:{task}:tasks.cancel");
    if failed > 0 {
        use std::fmt::Write as _;
        write!(&mut key, ":{failed}").expect("writing to a String cannot fail");
    }
    let fingerprint = hex::encode(Sha256::digest(key.as_bytes()));
    let cancel = super::task_copy_cancel::CopyCancellation {
        owner: CopyOwner { task, project },
        instance,
        node,
        caller: "proof-pool",
        request_id: None,
        key: &key,
        fingerprint: &fingerprint,
        workspace,
    };
    cancel.record(tx, admission).await.map(Some)
}
