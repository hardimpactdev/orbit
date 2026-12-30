use std::{future::Future, pin::Pin};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use orbit_proto::ask;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::uplink::{ANSWER, Uplink};

/// An answer a forwarder waits for.
pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The Hub's record of per-Instance credentials, behind [`CredentialClient`] on a node.
pub trait CredentialVerifier: Send + Sync {
    /// Which Instance holds `credential`.
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision>;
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

    /// The SHA-256 the Hub records, and sends to the Instance's node in place of the credential. The credential is 32
    /// random bytes, so its digest reveals nothing about it.
    pub fn digest(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.0.as_bytes()))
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
///
/// No Instance is guarded any more, so `guarded` is always false and nobody reads it. The Hub keeps sending it, because an
/// agent at `60f6ad36` does not decode an answer without it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CredentialDecision {
    /// The Instance's current credential.
    Issued {
        /// The Instance the credential belongs to.
        instance_id: i64,
        /// The credential to provision into the container.
        credential: InstanceCredential,
        /// Always false.
        #[serde(default)]
        guarded: bool,
    },
    /// The presented credential is the Instance's current one.
    Verified {
        /// The Instance the credential belongs to.
        instance_id: i64,
        /// Always false.
        #[serde(default)]
        guarded: bool,
    },
    /// Read-only verification found no issued credential. This does not authenticate the key.
    Unissued {
        /// The Instance served by this node.
        instance_id: i64,
        /// Always false.
        #[serde(default)]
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
pub struct CredentialClient(Uplink);

impl CredentialClient {
    /// Uses the node's existing NATS connection and its own request subject.
    pub fn new(client: async_nats::Client, prefix: &str, node: &str) -> Self {
        Self(Uplink::over_nats(client, prefix, node))
    }

    /// Uses the way to the Hub that the node has.
    #[must_use]
    pub const fn over(uplink: Uplink) -> Self {
        Self(uplink)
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
        let answer = self.0.ask(ask::MODEL_CREDENTIAL, payload, ANSWER).await;
        answer
            .ok()
            .and_then(|answer| serde_json::from_slice(&answer).ok())
            .unwrap_or(CredentialDecision::Unavailable)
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
        assert_eq!(credential.digest().len(), 43);
        assert!(!credential.digest().contains("AAAA"));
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

    /// The answers of a Hub at `60f6ad36` byte for byte, as its agents need them: they have no default for `guarded`. The
    /// next Hub can leave it out.
    #[test]
    fn answers_keep_the_guard_an_agent_of_the_previous_release_needs() {
        let secret = "instance-7.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        for (decision, wire) in [
            (
                CredentialDecision::Issued {
                    instance_id: 7,
                    credential: InstanceCredential::new(secret.into()),
                    guarded: false,
                },
                format!(
                    r#"{{"decision":"issued","instance_id":7,"credential":"{secret}","guarded":false}}"#
                ),
            ),
            (
                CredentialDecision::Verified {
                    instance_id: 7,
                    guarded: false,
                },
                r#"{"decision":"verified","instance_id":7,"guarded":false}"#.into(),
            ),
            (
                CredentialDecision::Unissued {
                    instance_id: 7,
                    guarded: false,
                },
                r#"{"decision":"unissued","instance_id":7,"guarded":false}"#.into(),
            ),
        ] {
            assert_eq!(serde_json::to_string(&decision).unwrap(), wire);
            for wire in [wire.clone(), wire.replace(r#","guarded":false"#, "")] {
                assert_eq!(
                    serde_json::from_str::<CredentialDecision>(&wire).unwrap(),
                    decision
                );
            }
        }
    }
}
