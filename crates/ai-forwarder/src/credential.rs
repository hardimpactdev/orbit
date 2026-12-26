use std::{future::Future, pin::Pin};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::Admission;

/// An answer a forwarder waits for.
pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The node's own copy of its Instances' credentials: [`crate::Access`], or the agent that holds it.
pub trait CredentialVerifier: Send + Sync {
    /// Whether `credential` admits a request on this node.
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, Admission>;
}

/// The Core NATS subject for a node's per-Instance AI Router credential requests.
pub fn credential_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.ai_router_credential")
}

/// A Hub-issued AI Router credential, `instance-<id>.<base64url(32 random bytes)>`. It has the shape of a seed
/// placeholder, so the placeholder recognizers treat it as Orbit-managed, but it is random and never derived from a
/// node seed. Debug output never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceCredential(String);

impl InstanceCredential {
    /// Wraps a credential read from the Hub's record or presented by a container.
    pub fn new(value: String) -> Self {
        Self(value)
    }

    /// The credential to write into the container or to compare.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The SHA-256 the Hub records and sends to nodes in place of the credential. The credential is 32 random bytes, so
    /// its digest reveals nothing about it.
    pub fn digest(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.0.as_bytes()))
    }

    /// The Instance the credential names, when it has the credential shape. Only the Hub's digest proves it.
    pub fn instance_id(&self) -> Option<i64> {
        let (container, _) = self.0.rsplit_once('.')?;
        let id = container.strip_prefix("instance-")?.parse::<i64>().ok()?;
        (id > 0 && container == format!("instance-{id}")).then_some(id)
    }
}

impl std::fmt::Debug for InstanceCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InstanceCredential(..)")
    }
}

/// A node's request for the current credential of one of its Instances, to provision it. The Hub issues one on the first
/// request. A revoked Instance stays revoked.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialRequest {
    /// An Instance on the requesting node.
    pub instance_id: i64,
}

/// The Hub's answer to a [`CredentialRequest`].
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialDecision {
    /// The Instance's current credential.
    Issued {
        /// The Instance the credential belongs to.
        instance_id: i64,
        /// The credential to provision into the container.
        credential: InstanceCredential,
    },
    /// The Instance's credential was revoked. Only an explicit reissue restores access.
    Revoked,
    /// The Instance does not belong to this node, is a production Instance, or has been removed.
    InstanceDenied,
    /// The Hub could not read or record the credential.
    Unavailable,
}

/// A node's connection to the Hub's per-Instance credential responder.
#[derive(Debug, Clone)]
pub struct CredentialClient {
    client: async_nats::Client,
    subject: String,
}

impl CredentialClient {
    /// Uses the node's existing NATS connection and its own request subject.
    pub fn new(client: async_nats::Client, prefix: &str, node: &str) -> Self {
        Self {
            client,
            subject: credential_subject(prefix, node),
        }
    }

    /// The Instance's current credential. The Hub issues one on the first fetch and keeps a revoked Instance revoked;
    /// a fetch never reissues.
    pub async fn fetch(&self, instance_id: i64) -> CredentialDecision {
        let Ok(payload) = serde_json::to_vec(&CredentialRequest { instance_id }) else {
            return CredentialDecision::Unavailable;
        };
        match self
            .client
            .request(self.subject.clone(), payload.into())
            .await
        {
            Ok(reply) => {
                serde_json::from_slice(&reply.payload).unwrap_or(CredentialDecision::Unavailable)
            }
            Err(_) => CredentialDecision::Unavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_wire_names_its_instance_and_never_prints_the_secret() {
        let secret = "instance-7.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let credential = InstanceCredential::new(secret.into());
        assert_eq!(credential.instance_id(), Some(7));
        assert!(!credential.digest().contains("AAAA"));
        let decision = CredentialDecision::Issued {
            instance_id: 7,
            credential,
        };
        assert!(!format!("{decision:?}").contains(secret));
        let wire = serde_json::to_value(&decision).unwrap();
        assert_eq!(wire["decision"], "issued");
        assert_eq!(wire["credential"], secret);
        for shape in [
            "instance-07.x",
            "instance-0.x",
            "instance-7",
            "task-7.x",
            "instance-x.y",
        ] {
            assert_eq!(
                InstanceCredential::new(shape.into()).instance_id(),
                None,
                "{shape}"
            );
        }
    }
}
