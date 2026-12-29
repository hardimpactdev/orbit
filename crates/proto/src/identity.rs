//! A node's identity on NATS, on the bulk lane and in its forwarding proof, and how an agent from before it gets it.
//!
//! The identity is the random UUID the Hub gave the node (`nodes.id`). An agent that has none yet knows itself by its node's
//! name, and that is its token on the wire. It asks for its identity on its own subject ([`subject`]) once its orders are
//! done, stores the answer and comes back as that identity, for good. The Hub sends nothing new to the name from its answer
//! on, and answers [`BUSY`] while the node has work under way.

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use uuid::{Uuid, Variant};

/// The variable of `agent.env` that holds the node's identity. The Hub writes it when it enrolls the node.
pub const NODE_ID_VAR: &str = "ORBIT_NODE_ID";
/// The file in the state folder of a Linux agent that holds the identity the agent got for its name.
pub const NODE_ID_FILE: &str = "node_id";
/// The last token of [`subject`].
pub const ENDPOINT: &str = "migrate_identity";
/// The node has work under way. The agent asks again.
pub const BUSY: &str = "node.busy";
/// The Hub could not answer. The agent asks again.
pub const UNAVAILABLE: &str = "hub.failed";
/// The request is none, or not from a node that still has its name.
pub const REFUSED: &str = "node.identity_refused";

const CONTEXT: &[u8] = b"orbit-node-identity:v1\0";

/// Where the agent that is `node` on the wire asks for its identity.
#[must_use]
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.{ENDPOINT}")
}

/// Whether `text` is a node's identity: a UUIDv4 in the one spelling the Hub writes.
#[must_use]
pub fn is_node_id(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|id| {
        id.get_version_num() == 4
            && id.get_variant() == Variant::RFC4122
            && id.hyphenated().to_string() == text
    })
}

/// The client name of the main connection of the agent that is `token` on the wire: it says that the node is online.
#[must_use]
pub fn client(token: &str) -> String {
    format!("orbit-agent {token}")
}

/// The client name of another connection of the same agent, for `purpose`, one of [`PURPOSES`].
#[must_use]
pub fn side_client(token: &str, purpose: &str) -> String {
    format!("orbit-agent {token} {purpose}")
}

pub const WEBSOCKET_APPS: &str = "websocket apps";
pub const MODEL_FORWARDER: &str = "model forwarder";
pub const FIREWALL_CONFIRMATION: &str = "firewall confirmation";
/// What an agent opens other connections for.
pub const PURPOSES: [&str; 3] = [WEBSOCKET_APPS, MODEL_FORWARDER, FIREWALL_CONFIRMATION];
/// The client names of the other connections of an agent from before identities that do not say whose they are.
pub const UNNAMED_CLIENTS: [&str; 2] = [
    "orbit-agent model forwarder",
    "orbit-agent firewall confirmation",
];

/// What the agent asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Made for this request, so an earlier answer is none to it.
    pub nonce: Uuid,
}

impl Request {
    #[must_use]
    #[expect(clippy::new_without_default, reason = "every request is another one")]
    pub fn new() -> Self {
        Self {
            nonce: Uuid::new_v4(),
        }
    }
}

/// What the Hub answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Identity(Identity),
    Refused { code: String, message: String },
}

/// The node's identity, signed with the Hub's key over the request it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub node_id: String,
    /// In hexadecimal.
    pub signature: String,
}

/// Every part with its length before it, so no two answers have one message.
fn message(request: &Request, node: &str, nats_key: &str, node_id: &str) -> Vec<u8> {
    let mut message = CONTEXT.to_vec();
    message.extend(request.nonce.as_bytes());
    for part in [node, nats_key, node_id] {
        message.extend((part.len() as u64).to_be_bytes());
        message.extend(part.as_bytes());
    }
    message
}

impl Identity {
    /// The answer to `request` of the agent that is `node` on the wire and holds the key `nats_key`.
    #[must_use]
    pub fn sign(
        key: &SigningKey,
        request: &Request,
        node: &str,
        nats_key: &str,
        node_id: String,
    ) -> Self {
        let signature = key.sign(&message(request, node, nats_key, &node_id));
        Self {
            signature: data_encoding::HEXLOWER.encode(&signature.to_bytes()),
            node_id,
        }
    }

    /// Whether the Hub with the public key `hub` answered `request` of this agent with it.
    #[must_use]
    pub fn verify(&self, hub: &[u8; 32], request: &Request, node: &str, nats_key: &str) -> bool {
        let signature = data_encoding::HEXLOWER
            .decode(self.signature.as_bytes())
            .ok()
            .and_then(|bytes| Signature::from_slice(&bytes).ok());
        let (Ok(key), Some(signature)) = (VerifyingKey::from_bytes(hub), signature) else {
            return false;
        };
        let message = message(request, node, nats_key, &self.node_id);
        is_node_id(&self.node_id) && key.verify_strict(&message, &signature).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_is_a_lowercase_uuid_v4() {
        assert!(is_node_id(&Uuid::new_v4().to_string()));
        for other in [
            "n1",
            "",
            "7D9F1C1E-5B1A-4C57-9C1C-3B1F0E6A2D11",
            "7d9f1c1e5b1a4c579c1c3b1f0e6a2d11",
            "7d9f1c1e-5b1a-1c57-9c1c-3b1f0e6a2d11",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(!is_node_id(other), "{other}");
        }
    }

    #[test]
    fn an_answer_counts_only_from_the_pinned_hub_for_this_agents_request() {
        let [hub, other] = [[1; 32], [2; 32]].map(|seed| SigningKey::from_bytes(&seed));
        let public = hub.verifying_key().to_bytes();
        let (request, id) = (Request::new(), Uuid::new_v4().to_string());
        let answer = Identity::sign(&hub, &request, "n1", "UKEY", id.clone());
        assert!(answer.verify(&public, &request, "n1", "UKEY"));

        assert!(!answer.verify(&public, &Request::new(), "n1", "UKEY"));
        assert!(!answer.verify(&public, &request, "n2", "UKEY"));
        assert!(!answer.verify(&public, &request, "n1", "UOTHER"));
        assert!(!answer.verify(&other.verifying_key().to_bytes(), &request, "n1", "UKEY"));
        let another = Identity {
            node_id: Uuid::new_v4().to_string(),
            ..answer.clone()
        };
        assert!(!another.verify(&public, &request, "n1", "UKEY"));
        let damaged = Identity {
            signature: "00".into(),
            ..answer
        };
        assert!(!damaged.verify(&public, &request, "n1", "UKEY"));
        let named = Identity::sign(&hub, &request, "n1", "UKEY", "n1".into());
        assert!(!named.verify(&public, &request, "n1", "UKEY"));
    }

    #[test]
    fn every_connection_of_an_agent_says_whose_it_is() {
        assert_eq!(subject("alt", "n1"), "alt.agent.n1.migrate_identity");
        assert_eq!(client("n1"), "orbit-agent n1");
        assert_eq!(
            side_client("n1", WEBSOCKET_APPS),
            "orbit-agent n1 websocket apps"
        );
        for purpose in PURPOSES {
            assert_ne!(side_client("n1", purpose), client("n1"));
        }
    }
}
