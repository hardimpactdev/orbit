//! The identity of a node: a random UUIDv4 the Hub gives it when it records it (`nodes.id`), and never changes.
//!
//! Relationships, permissions, Operations and locks hold a [`NodeId`]. A node's `name` is what people call it and its
//! `wireguard_ip` is where it is reached: both can change, and another node can have either later. A name becomes a
//! [`NodeId`] where a request enters the Hub, and a [`NodeId`] becomes the current name where an answer or a message to
//! an agent leaves it ([`crate::db::node_ids`]).

use std::{fmt, str::FromStr};

use laravel::db::Row;
use uuid::{Uuid, Variant};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(Uuid);

impl NodeId {
    /// A new node's identity. It says nothing about the node: not its name, not its address.
    #[must_use]
    #[expect(
        clippy::new_without_default,
        reason = "every call makes another identity"
    )]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// The identity in column `index` of `row`.
    pub fn read(row: &Row, index: usize) -> laravel::Result<Self> {
        row.try_get::<String>(index)?
            .parse()
            .map_err(|err: InvalidNodeId| laravel::Error::msg(err.to_string()))
    }
}

/// A text that is no [`NodeId`]. It does not repeat the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidNodeId;

impl fmt::Display for InvalidNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a node ID is a lowercase hyphenated UUIDv4")
    }
}

impl std::error::Error for InvalidNodeId {}

impl FromStr for NodeId {
    type Err = InvalidNodeId;

    /// Reads only the form [`fmt::Display`] writes, so one node never has two spellings of its identity.
    fn from_str(text: &str) -> Result<Self, InvalidNodeId> {
        let id = Uuid::parse_str(text).map_err(|_| InvalidNodeId)?;
        (id.get_version_num() == 4
            && id.get_variant() == Variant::RFC4122
            && id.to_string() == text)
            .then_some(Self(id))
            .ok_or(InvalidNodeId)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_id_is_a_random_uuid_with_one_spelling() {
        let id = NodeId::new();
        assert_ne!(id, NodeId::new());
        assert_eq!(id.to_string().parse(), Ok(id));
        for other in [
            "n1",
            "10.44.0.7",
            "",
            // Upper case, without hyphens, another version and the nil UUID.
            "7D9F1C1E-5B1A-4C57-9C1C-3B1F0E6A2D11",
            "7d9f1c1e5b1a4c579c1c3b1f0e6a2d11",
            "7d9f1c1e-5b1a-1c57-9c1c-3b1f0e6a2d11",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert_eq!(other.parse::<NodeId>(), Err(InvalidNodeId), "{other}");
        }
    }
}
