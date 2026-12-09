use std::collections::{BTreeMap, BTreeSet};

use async_nats::jetstream::{self, kv};
use hyper::body::Bytes;

use crate::{Guards, bucket};

/// The Gateway-owned model rules. Each node has one authoritative policy and one push key.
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
        let payload = Bytes::from(serde_json::to_vec(&Guards { revision, models })?);
        // A live Core subscriber can see a CAS attempt before JetStream accepts it.
        // Publish to the node's push key only after the authoritative write succeeds.
        self.0.update(&key, payload.clone(), expected).await?;
        self.0.put(node, payload).await?;
        Ok(())
    }
}
