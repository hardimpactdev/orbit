//! The control messages of the bulk lane. The bytes never cross the message bus: they go over mutual TLS between the two ends of a
//! signed ticket (`crates/bulk`).
//!
//! A node asks the Hub on its own subject ([`crate::subject::object_read`]), so the Hub knows who asks. It asks for a
//! certificate over a key it made in memory, and for the ticket of an artifact the Hub keeps for it or expects from it.
//! A ticket between two nodes comes with the orders: [`Offer`] to the source, `ticket` in the import to the destination.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// Which way an artifact moves between a node and the Hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Download,
    Upload,
}

/// What a node asks the Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// A certificate for the node over this public key, a PEM `PUBLIC KEY`.
    Certify { public_key: String },
    /// A ticket for an artifact in the Hub's store.
    Ticket {
        artifact: String,
        direction: Direction,
    },
}

/// What the Hub answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The node's certificate and the Fleet Root CA certificate, both PEM.
    Certificate {
        certificate: String,
        root: String,
    },
    Ticket {
        ticket: String,
    },
    Refused {
        code: String,
        message: String,
    },
}

/// The params of [`crate::action::BULK_OFFER`]: the source node lets the ticket's destination read a staged artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub ticket: String,
    /// The destination's addresses, which the source's firewall admits to its bulk port until the release.
    pub from: Vec<Ipv4Addr>,
}

/// The params of [`crate::action::BULK_FETCH`]: the destination node reads the artifact of `ticket`, `bytes` bytes of
/// SHA-256 `sha256`, and keeps it for the order that uses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetch {
    pub ticket: String,
    pub sha256: String,
    pub bytes: u64,
}

/// The params of [`crate::action::BULK_RELEASE`]: what the node staged or received under the name goes, with its offer
/// and firewall rules. An artifact that is not there is released already.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub artifact: String,
}

/// The member of `node.converge` and `role.add` params that carries the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_PARAM: &str = "hub_public_key";

/// The variable of the agent's environment file that pins the Hub's ed25519 public key, unpadded base64url.
pub const HUB_KEY_VAR: &str = "ORBIT_HUB_PUBLIC_KEY";

/// Reads a Hub public key as [`HUB_KEY_VAR`] and [`HUB_KEY_PARAM`] carry it.
pub fn parse_hub_key(text: &str) -> Option<[u8; 32]> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text.trim())
        .ok()?
        .try_into()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_key_is_32_bytes_of_base64url() {
        assert_eq!(parse_hub_key(&"A".repeat(43)), Some([0; 32]));
        for bad in ["", "AAAA", &"A".repeat(44), &"!".repeat(43)] {
            assert_eq!(parse_hub_key(bad), None, "{bad}");
        }
    }
}
