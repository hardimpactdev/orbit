use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::{self, kv};
use hyper::body::Bytes;

use crate::{Guards, TaskGuard, TaskGuardDecision, bucket};

#[derive(serde::Serialize, serde::Deserialize)]
struct TaskEntry {
    guard: TaskGuard,
    requests: u64,
}

impl TaskEntry {
    fn admit(&mut self, model: &str) -> TaskGuardDecision {
        if !self.guard.allowed_models.contains(model) {
            return TaskGuardDecision::ModelDenied;
        }
        if self
            .guard
            .max_requests
            .is_some_and(|max| self.requests >= max)
        {
            return TaskGuardDecision::QuotaExceeded;
        }
        self.requests = self.requests.saturating_add(1);
        TaskGuardDecision::Allow
    }
}

fn task_key(instance_id: i64) -> String {
    format!("task.instance-{instance_id}")
}

/// Gateway-owned task guards and versioned node policies.
#[derive(Debug)]
pub struct GuardStore(kv::Store);

impl GuardStore {
    /// Opens the namespaced guard bucket, creating it on first use.
    ///
    /// # Errors
    ///
    /// Returns a `JetStream` error when the bucket cannot be opened.
    pub async fn open(
        nats: async_nats::Client,
        prefix: &str,
    ) -> Result<Self, jetstream::context::CreateKeyValueError> {
        jetstream::new(nats)
            .create_key_value(kv::Config {
                bucket: bucket(prefix),
                ..Default::default()
            })
            .await
            .map(Self)
    }

    /// Reads the committed snapshot for a node.
    ///
    /// # Errors
    ///
    /// Returns an error if `JetStream` is unavailable or the stored data is invalid.
    pub async fn snapshot(&self, node: &str) -> anyhow::Result<Guards> {
        self.0.get(format!("state.{node}")).await?.map_or_else(
            || Ok(Guards::default()),
            |body| Ok(serde_json::from_slice(&body)?),
        )
    }

    /// Atomically replaces a node's container rules, then publishes the committed revision.
    ///
    /// # Errors
    ///
    /// Returns an error if another writer updated the policy, or the update cannot be stored
    /// or announced. A caller can retry with the full policy.
    pub async fn replace(
        &self,
        node: &str,
        models: BTreeMap<String, BTreeSet<String>>,
    ) -> anyhow::Result<()> {
        self.replace_tagged(node, models, BTreeSet::new()).await
    }

    /// Atomically replaces a node's container rules and the Hub's guarded-container tags, then publishes the
    /// committed revision. An untagged container without a rule keeps every model.
    ///
    /// # Errors
    ///
    /// As [`Self::replace`].
    pub async fn replace_tagged(
        &self,
        node: &str,
        models: BTreeMap<String, BTreeSet<String>>,
        guarded: BTreeSet<String>,
    ) -> anyhow::Result<()> {
        let key = format!("state.{node}");
        let entry = self.0.entry(&key).await?;
        let (previous, expected) = match entry {
            Some(entry) => (
                serde_json::from_slice::<Guards>(&entry.value)?.revision,
                entry.revision,
            ),
            None => (0, 0),
        };
        let revision = previous
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("model guard revision overflow"))?;
        let payload = Bytes::from(serde_json::to_vec(&Guards {
            revision,
            models,
            guarded,
        })?);
        // A live Core subscriber can see a CAS attempt before JetStream accepts it.
        // Publish to the node's push key only after the authoritative write succeeds.
        self.0.update(&key, payload.clone(), expected).await?;
        self.0.put(node, payload).await?;
        Ok(())
    }

    /// The task policy of an Instance, or `None` when it has none.
    /// # Errors
    /// Returns an error if `JetStream` cannot read the entry or the entry is unreadable.
    pub async fn read_task(&self, instance_id: i64) -> anyhow::Result<Option<TaskGuard>> {
        self.0
            .get(task_key(instance_id))
            .await?
            .map(|body| Ok(serde_json::from_slice::<TaskEntry>(&body)?.guard))
            .transpose()
    }

    /// Writes a task policy, preserving its request count on update. Callers hold the Instance guard lock.
    /// # Errors
    /// Returns an error if `JetStream` cannot read or write the entry, or the stored data is invalid.
    pub async fn write_task(&self, instance_id: i64, guard: TaskGuard) -> anyhow::Result<()> {
        let key = task_key(instance_id);
        let requests = self
            .0
            .get(&key)
            .await?
            .map(|body| serde_json::from_slice::<TaskEntry>(&body))
            .transpose()?
            .map_or(0, |entry| entry.requests);
        let payload = serde_json::to_vec(&TaskEntry { guard, requests })?;
        self.0.put(key, payload.into()).await?;
        Ok(())
    }

    /// Removes the task policy and request count. Callers hold the Instance guard lock.
    /// # Errors
    /// Returns an error if `JetStream` cannot read or remove the entry.
    pub async fn remove_task(&self, instance_id: i64) -> anyhow::Result<()> {
        let key = task_key(instance_id);
        if self.0.get(&key).await?.is_some() {
            self.0.purge(key).await?;
        }
        Ok(())
    }

    /// Checks a stored task guard and commits the quota admission before allowing a model request.
    /// Callers hold the Instance guard lock across this call and policy changes.
    /// # Errors
    /// Returns an error if the expected entry is missing, invalid, or `JetStream` cannot commit the admission.
    pub async fn admit_task(
        &self,
        instance_id: i64,
        model: Option<&str>,
    ) -> anyhow::Result<TaskGuardDecision> {
        let key = task_key(instance_id);
        let body = self
            .0
            .get(&key)
            .await?
            .ok_or_else(|| anyhow::anyhow!("task guard missing"))?;
        let mut entry: TaskEntry = serde_json::from_slice(&body)?;
        let Some(model) = model else {
            return Ok(TaskGuardDecision::Filter {
                models: entry.guard.allowed_models,
            });
        };
        let decision = entry.admit(model);
        if decision == TaskGuardDecision::Allow {
            let payload = serde_json::to_vec(&entry)?;
            self.0.put(key, payload.into()).await?;
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskEntry, TaskGuard, TaskGuardDecision};

    #[test]
    fn a_task_budget_counts_only_admitted_models_and_survives_policy_changes() {
        let mut entry = TaskEntry {
            guard: TaskGuard {
                allowed_models: ["model".into()].into(),
                max_requests: Some(1),
            },
            requests: 0,
        };
        assert_eq!(entry.admit("other"), TaskGuardDecision::ModelDenied);
        assert_eq!(entry.admit("model"), TaskGuardDecision::Allow);
        assert_eq!(entry.admit("model"), TaskGuardDecision::QuotaExceeded);
        entry.guard.max_requests = Some(2);
        assert_eq!(entry.admit("model"), TaskGuardDecision::Allow);
        assert_eq!(entry.admit("model"), TaskGuardDecision::QuotaExceeded);
    }
}
