use std::{collections::BTreeSet, future::Future, pin::Pin};

use serde::{Deserialize, Serialize};

/// A Hub answer a forwarder waits for.
pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The Hub's per-request task guard, behind [`TaskGuardClient`] on a node.
pub(crate) trait TaskGuards: Send + Sync {
    /// The Hub's decision for one model request, or discovery when `model` is `None`.
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision>;
}

/// The Hub's record of per-Instance credentials, behind [`CredentialClient`] on a node.
pub trait CredentialVerifier: Send + Sync {
    /// Which Instance holds `credential`, and whether the Hub tagged it as guarded.
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision>;
}

/// The Core NATS subject for a node's per-request task guard checks.
pub fn task_guard_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.ai_router_task_guard")
}

/// The model policy and optional lifetime request budget of an Instance.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskGuard {
    /// Exact model IDs. An empty set denies every model.
    pub allowed_models: BTreeSet<String>,
    /// Total admitted model requests over the lifetime of the guard.
    pub max_requests: Option<u64>,
}

/// Checks a model request, or reads the model allowlist for discovery.
#[derive(Debug, Serialize, Deserialize)]
pub struct TaskGuardRequest {
    /// The Instance authenticated by the node forwarder.
    pub instance_id: i64,
    /// None for discovery, which does not consume quota.
    pub model: Option<String>,
}

/// Gateway decision sent to the node before it starts a model request.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskGuardDecision {
    /// The request can proceed.
    Allow,
    /// Limit discovery to these models.
    Filter {
        /// Exact IDs to show in the model catalog.
        models: BTreeSet<String>,
    },
    /// The model is outside the task's allowlist.
    ModelDenied,
    /// The task has reached its request limit.
    QuotaExceeded,
    /// The Instance does not belong to this node or has been removed.
    InstanceDenied,
    /// The Gateway could not verify the guard or reserve quota.
    Unavailable,
}

/// The node's authenticated connection to the Gateway's task guard responder.
#[derive(Debug)]
pub struct TaskGuardClient {
    client: async_nats::Client,
    subject: String,
}

impl TaskGuardClient {
    /// Uses the node's existing NATS connection and its own request subject.
    pub fn new(client: async_nats::Client, prefix: &str, node: &str) -> Self {
        Self {
            client,
            subject: task_guard_subject(prefix, node),
        }
    }

    async fn decide(&self, container: &str, model: Option<&str>) -> TaskGuardDecision {
        let Some(instance_id) = container
            .strip_prefix("instance-")
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0 && container == format!("instance-{id}"))
        else {
            return TaskGuardDecision::InstanceDenied;
        };
        let request = TaskGuardRequest {
            instance_id,
            model: model.map(str::to_owned),
        };
        let Ok(payload) = serde_json::to_vec(&request) else {
            return TaskGuardDecision::Unavailable;
        };
        match self
            .client
            .request(self.subject.clone(), payload.into())
            .await
        {
            Ok(reply) => {
                serde_json::from_slice(&reply.payload).unwrap_or(TaskGuardDecision::Unavailable)
            }
            Err(_) => TaskGuardDecision::Unavailable,
        }
    }
}

impl TaskGuards for TaskGuardClient {
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        Box::pin(self.decide(container, model))
    }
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

    /// The Instance the credential names, when it has the credential shape. Only the Hub's record proves it.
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

/// A node's request about one Instance's AI Router credential.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum CredentialRequest {
    /// The Instance's current credential, issued on the first fetch. A revoked Instance stays revoked.
    Fetch {
        /// An Instance on the requesting node.
        instance_id: i64,
    },
    /// Which Instance holds the credential a container presented.
    Verify {
        /// The presented credential.
        credential: InstanceCredential,
    },
}

/// The Hub's answer to a [`CredentialRequest`].
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialDecision {
    /// The Instance's current credential and its guard tag.
    Issued {
        /// The Instance the credential belongs to.
        instance_id: i64,
        /// The credential to provision into the container.
        credential: InstanceCredential,
        /// The Hub tagged the container as guarded: every model request goes through its task guard.
        guarded: bool,
    },
    /// The presented credential is the Instance's current one.
    Verified {
        /// The Instance the credential belongs to.
        instance_id: i64,
        /// The Hub tagged the container as guarded. An untagged development or feature Instance can use every model.
        guarded: bool,
    },
    /// Read-only verification found no issued credential. This does not authenticate the key.
    Unissued {
        /// The Instance served by this node.
        instance_id: i64,
        /// Whether the Instance must pass the task guard.
        guarded: bool,
    },
    /// The Instance's credential was revoked. Only an explicit reissue restores access.
    Revoked,
    /// The presented credential is not the Instance's current one.
    Unknown,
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
        self.ask(&CredentialRequest::Fetch { instance_id }).await
    }

    /// Which Instance holds `credential`, as the Hub records it now.
    pub async fn check(&self, credential: &InstanceCredential) -> CredentialDecision {
        self.ask(&CredentialRequest::Verify {
            credential: credential.clone(),
        })
        .await
    }

    async fn ask(&self, request: &CredentialRequest) -> CredentialDecision {
        let Ok(payload) = serde_json::to_vec(request) else {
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

impl CredentialVerifier for CredentialClient {
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(self.check(credential))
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
        let decision = CredentialDecision::Issued {
            instance_id: 7,
            credential: credential.clone(),
            guarded: false,
        };
        assert!(!format!("{decision:?}").contains(secret));
        let wire = serde_json::to_value(&decision).unwrap();
        assert_eq!(wire["decision"], "issued");
        assert_eq!(wire["credential"], secret);
        let request: CredentialRequest = serde_json::from_str(&format!(
            r#"{{"request":"verify","credential":"{secret}"}}"#
        ))
        .unwrap();
        assert!(matches!(request, CredentialRequest::Verify { credential: c } if c == credential));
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
