//! Hub-owned internet policy, independent of model forwarding.

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, net::SocketAddr};

/// The whole policy of one node, as the Hub answers it. It replaces the one before.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Policy {
    /// The Hub's private HTTP address.
    pub origin: Option<SocketAddr>,
    pub instances: BTreeMap<u64, Instance>,
}

/// The policy as the node keeps it on disk for its proxy.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    /// The node counts every policy it installs, so the proxy sees that there is a new one.
    pub revision: u64,
    pub origin: Option<SocketAddr>,
    pub instances: BTreeMap<u64, Instance>,
}

impl Snapshot {
    #[must_use]
    pub fn new(revision: u64, Policy { origin, instances }: Policy) -> Self {
        Self {
            revision,
            origin,
            instances,
        }
    }

    #[must_use]
    pub fn policy(self) -> Policy {
        Policy {
            origin: self.origin,
            instances: self.instances,
        }
    }
}

/// An empty allow list leaves the public IPv4 filter unchanged.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Instance {
    pub allow: Vec<String>,
}
