use std::collections::BTreeSet;

use axum::{body::Bytes, response::Response};
use laravel::container::Inject;
use orbit_ai_forwarder::{GuardStore, TaskGuard, TaskGuardDecision, TaskGuardRequest};
use orbit_extension::{Host, HostResult, InstanceFacts, Refusal};
use serde::Deserialize;

const OPERATION: &str = "ai_router.task_guard";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    instance_id: i64,
    allowed_models: Option<Vec<String>>,
    max_requests: Option<u64>,
    #[serde(default)]
    remove: bool,
}

impl Input {
    fn parse(body: &[u8]) -> HostResult<(i64, Option<TaskGuard>)> {
        let input: Self = serde_json::from_slice(body).map_err(|_| {
            invalid("Send an instance_id and allowed_models with an optional max_requests, or instance_id and remove: true.")
        })?;
        if input.instance_id <= 0 {
            return Err(invalid("instance_id must be a positive Instance ID."));
        }
        if input.remove {
            if input.allowed_models.is_some() || input.max_requests.is_some() {
                return Err(invalid("A removal cannot include a model policy or quota."));
            }
            return Ok((input.instance_id, None));
        }
        let models = input
            .allowed_models
            .ok_or_else(|| invalid("allowed_models is required when writing a guard."))?;
        Ok((
            input.instance_id,
            Some(TaskPolicy::new(models, input.max_requests)?.0),
        ))
    }
}

/// A validated task-level model allowlist and request limit.
#[derive(Debug)]
pub struct TaskPolicy(TaskGuard);

impl TaskPolicy {
    /// Validates the model IDs. An empty allowlist denies all models.
    ///
    /// # Errors
    ///
    /// Refuses malformed model IDs or a list longer than 128.
    pub fn new(models: Vec<String>, max_requests: Option<u64>) -> HostResult<Self> {
        if models.len() > 128
            || models.iter().any(|model| {
                model.is_empty()
                    || model.chars().count() > 256
                    || model.chars().any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err(invalid(
                "Provide at most 128 model IDs of 1 to 256 characters without whitespace or control characters.",
            ));
        }
        Ok(Self(TaskGuard {
            allowed_models: models.into_iter().collect(),
            max_requests,
        }))
    }

    /// Applies this policy using the same lock, admission, and KV write as `ai_router.task_guard`.
    ///
    /// # Errors
    ///
    /// Refuses an unavailable Instance or an unavailable guard store.
    pub async fn apply(self, host: &dyn Host, id: i64) -> HostResult<()> {
        let _lock = host.lock(super::SLUG, &lock_key(id)).await?;
        write(host, id, self.0).await
    }

    /// The live guard's allowed models, or `None` when the Instance has no guard.
    ///
    /// # Errors
    ///
    /// Refuses when the guard store cannot be read, or when the Instance is marked guarded but its entry is missing.
    pub async fn allowed(host: &dyn Host, id: i64) -> HostResult<Option<BTreeSet<String>>> {
        if !marked(host, id).await? {
            return Ok(None);
        }
        let store = GuardStore::open(host.nats()?, host.subject_prefix())
            .await
            .map_err(|_| unavailable())?;
        // A marked Instance whose guard entry is missing has an unknown allowlist, never an open one.
        store
            .read_task(id)
            .await
            .map_err(|_| unavailable())?
            .map(|guard| Some(guard.allowed_models))
            .ok_or_else(unavailable)
    }

    /// Adds `model` to the live guard's allowlist, keeping its request limit and its request count. An Instance without
    /// a guard, or a guard that already allows the model, is left as it is.
    ///
    /// # Errors
    ///
    /// Refuses when the guard store cannot be read or written; a marked Instance whose guard is missing is refused, so
    /// the caller never runs unguarded.
    pub async fn allow(host: &dyn Host, id: i64, model: &str) -> HostResult<()> {
        let _lock = host.lock(super::SLUG, &lock_key(id)).await?;
        if !marked(host, id).await? {
            return Ok(());
        }
        let store = GuardStore::open(host.nats()?, host.subject_prefix())
            .await
            .map_err(|_| unavailable())?;
        let mut guard = store
            .read_task(id)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        if guard.allowed_models.contains(model) {
            return Ok(());
        }
        guard.allowed_models.insert(model.to_owned());
        write(host, id, guard).await
    }

    /// Whether the Instance has a task guard: one was written and not yet removed.
    ///
    /// # Errors
    ///
    /// Refuses when the guard records cannot be read.
    pub async fn guarded(host: &dyn Host, id: i64) -> HostResult<bool> {
        marked(host, id).await
    }
}

pub(super) async fn route(host: Inject<dyn Host>, body: Bytes) -> HostResult<Response> {
    let (id, policy) = Input::parse(&body)?;
    let lock = host.lock(super::SLUG, &lock_key(id)).await?;
    if policy.is_some() {
        writable_instance(&*host, id).await?;
    }
    let job_host = host.clone();
    host.start_operation(
        OPERATION,
        lock,
        Box::pin(async move {
            if let Some(policy) = policy {
                write(&*job_host, id, policy).await
            } else {
                remove(&*job_host, id).await
            }
        }),
    )
    .await
}

pub(crate) async fn writable_instance(host: &dyn Host, id: i64) -> HostResult<InstanceFacts> {
    let instance = host
        .instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "resource.not_found", "The Instance was not found."))?;
    if instance.production || !matches!(instance.status.as_str(), "creating" | "active") {
        return Err(Refusal::conflict(
            "ai_router.instance_unavailable",
            "The guard requires an active or creating development Instance.",
        ));
    }
    Ok(instance)
}

async fn write(host: &dyn Host, id: i64, policy: TaskGuard) -> HostResult<()> {
    // Admission may have succeeded before an Instance destroy started.
    writable_instance(host, id).await?;
    let store = GuardStore::open(host.nats()?, host.subject_prefix())
        .await
        .map_err(|_| unavailable())?;
    // A failed or interrupted KV write keeps the cleanup intent. A marked Instance with a
    // missing guard cannot send model requests until a retry restores the policy.
    host.database()?
        .query("INSERT OR IGNORE INTO ai_router_guarded_instances (instance_id) VALUES (?1)")
        .bind(id)
        .statement()
        .await
        .map_err(|_| unavailable())?;
    // Tag before the policy lands: a tagged container without its policy is refused, never left unguarded.
    crate::credentials::retag(host, id).await?;
    store
        .write_task(id, policy)
        .await
        .map_err(|_| unavailable())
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
        crate::credentials::retag(host, id).await?;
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

pub(super) async fn check(
    host: &dyn Host,
    store: &GuardStore,
    node: &str,
    request: &TaskGuardRequest,
) -> HostResult<TaskGuardDecision> {
    let id = request.instance_id;
    let _lock = host.lock(super::SLUG, &lock_key(id)).await?;
    let Some(instance) = host.instance(id).await? else {
        return Ok(TaskGuardDecision::InstanceDenied);
    };
    if instance.production || instance.node != node || instance.status == "destroying" {
        return Ok(TaskGuardDecision::InstanceDenied);
    }
    if marked(host, id).await? {
        return store
            .admit_task(id, request.model.as_deref())
            .await
            .map_err(|_| unavailable());
    }
    Ok(if instance.restricted {
        TaskGuardDecision::InstanceDenied
    } else {
        TaskGuardDecision::Allow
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

fn invalid(message: &'static str) -> Refusal {
    Refusal::new(422, "validation_failed", message)
}

fn unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.guards_unavailable",
        "The task model guard could not be verified or changed.",
    )
}

#[cfg(test)]
mod tests {
    use super::Input;

    #[test]
    fn task_guard_input_distinguishes_deny_all_from_removal() {
        let (id, policy) =
            Input::parse(br#"{"instance_id":3,"allowed_models":[],"max_requests":0}"#)
                .expect("valid policy");
        assert_eq!(id, 3);
        let policy = policy.expect("empty models still install a guard");
        assert!(policy.allowed_models.is_empty());
        assert_eq!(policy.max_requests, Some(0));
        assert!(
            Input::parse(br#"{"instance_id":3,"remove":true}"#)
                .expect("valid removal")
                .1
                .is_none()
        );
        for invalid in [
            r#"{"instance_id":3}"#,
            r#"{"instance_id":3,"remove":true,"allowed_models":[]}"#,
            r#"{"instance_id":0,"allowed_models":[]}"#,
            r#"{"instance_id":3,"allowed_models":[" "]}"#,
            r#"{"instance_id":3,"allowed_models":[],"max_requests":-1}"#,
        ] {
            assert_eq!(
                Input::parse(invalid.as_bytes())
                    .expect_err("invalid guard")
                    .status,
                422
            );
        }
    }
}
