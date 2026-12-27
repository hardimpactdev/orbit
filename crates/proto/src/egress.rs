//! Hub-owned internet policy, independent of model forwarding.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

/// The whole policy of one node, as the Hub answers it. It replaces the one before. Each list is in it once, however many
/// Instances it is for, so it fits one message.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Policy {
    /// The Hub's private HTTP address.
    pub origin: Option<SocketAddr>,
    /// What every Instance may reach.
    pub global: Vec<String>,
    /// What the Instances of each Project may reach besides.
    pub projects: BTreeMap<i64, Vec<String>>,
    /// The Project of each Instance on the node.
    pub instances: BTreeMap<u64, i64>,
}

impl Policy {
    /// What each Instance may reach: the list for all, then its Project's.
    fn expand(&self) -> BTreeMap<u64, Instance> {
        let lists = |project| {
            self.global
                .iter()
                .chain(self.projects.get(project).into_iter().flatten())
        };
        self.instances
            .iter()
            .map(|(&id, project)| {
                let mut seen = BTreeSet::new();
                let allow = lists(project).filter(|host| seen.insert(*host)).cloned();
                (
                    id,
                    Instance {
                        allow: allow.collect(),
                    },
                )
            })
            .collect()
    }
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
    pub fn new(revision: u64, policy: &Policy) -> Self {
        Self {
            revision,
            origin: policy.origin,
            instances: policy.expand(),
        }
    }
}

/// An empty allow list leaves the public IPv4 filter unchanged.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Instance {
    pub allow: Vec<String>,
}
