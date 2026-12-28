//! What is left of the task model guards: the Hub writes none, answers every check of an agent of the previous release with
//! [`check`], and removes a guard an earlier Hub wrote together with its Instance.

use orbit_ai_forwarder::{GuardStore, TaskGuardDecision};
use orbit_extension::{Host, HostResult, InstanceFacts, Refusal};

pub(crate) async fn writable_instance(host: &dyn Host, id: i64) -> HostResult<InstanceFacts> {
    let instance = host
        .instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "resource.not_found", "The Instance was not found."))?;
    if instance.production || !matches!(instance.status.as_str(), "creating" | "active") {
        return Err(Refusal::conflict(
            "ai_router.instance_unavailable",
            "A credential requires an active or creating development Instance.",
        ));
    }
    Ok(instance)
}

async fn remove(host: &dyn Host, id: i64) -> HostResult<()> {
    if marked(host, id).await? {
        let store = GuardStore::open(host.nats()?, host.subject_prefix())
            .await
            .map_err(|_| unavailable())?;
        store.remove_task(id).await.map_err(|_| unavailable())?;
        host.database()?
            .query("DELETE FROM ai_router_guarded_instances WHERE instance_id = ?1")
            .bind(id)
            .statement()
            .await
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

pub(super) async fn teardown(id: i64) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| unavailable())?;
    let _lock = host.lock(super::SLUG, &lock_key(id)).await?;
    remove(&*host, id).await?;
    crate::credentials::revoke(&*host, id).await
}

/// Whether an Instance that `node` authenticated may use models. It may use every one: a guard an earlier Hub wrote no
/// longer counts, since nothing keeps its list up to date.
pub(super) async fn check(host: &dyn Host, node: &str, id: i64) -> HostResult<TaskGuardDecision> {
    let _lock = host.lock(super::SLUG, &lock_key(id)).await?;
    Ok(match host.instance(id).await? {
        Some(instance)
            if !instance.production && instance.node == node && instance.status != "destroying" =>
        {
            TaskGuardDecision::Allow
        }
        _ => TaskGuardDecision::InstanceDenied,
    })
}

pub(crate) async fn marked(host: &dyn Host, id: i64) -> HostResult<bool> {
    Ok(host
        .database()?
        .query("SELECT 1 FROM ai_router_guarded_instances WHERE instance_id = ?1")
        .bind(id)
        .select_one()
        .await
        .map_err(|_| unavailable())?
        .is_some())
}

pub(crate) fn lock_key(id: i64) -> String {
    format!("task-guard:{id}")
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.guards_unavailable",
        "The task model guard could not be removed.",
    )
}
