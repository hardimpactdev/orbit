//! Bridge ownership shared by the internet proxy and the services forwarder.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::Path,
};

use serde::{Deserialize, Serialize};

/// One complete snapshot published by the host agent. Contains no credentials.
#[derive(Debug, Serialize, Deserialize)]
pub struct OwnerList {
    /// Matches the agent's independently published revision.
    pub revision: u64,
    /// Only addresses with a single owner.
    pub owners: HashMap<Ipv4Addr, u64>,
}

/// The source of a request, independent of any guest-supplied headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Identity {
    /// The current Instance ID.
    Instance(u64),
    /// No unique owner.
    Unknown,
    /// No current, readable inventory.
    Unavailable,
}

/// Read the snapshot first, then check the agent's revision so a concurrent
/// replacement or a failed refresh cannot authorize from an older snapshot.
pub async fn resolve(directory: &Path, peer: IpAddr) -> Identity {
    let IpAddr::V4(address) = peer else {
        return Identity::Unknown;
    };
    let Ok(data) = tokio::fs::read(directory.join("owners.json")).await else {
        return Identity::Unavailable;
    };
    let Ok(list) = serde_json::from_slice::<OwnerList>(&data) else {
        return Identity::Unavailable;
    };
    let Ok(revision) = tokio::fs::read_to_string(directory.join("owners.revision")).await else {
        return Identity::Unavailable;
    };
    if list.revision == 0 || revision.parse() != Ok(list.revision) {
        return Identity::Unavailable;
    }
    list.owners
        .get(&address)
        .copied()
        .map_or(Identity::Unknown, Identity::Instance)
}

impl OwnerList {
    /// An address claimed by multiple containers or by a non-Instance is unknown.
    pub fn from_claims(
        revision: u64,
        claims: impl IntoIterator<Item = (Ipv4Addr, Option<u64>)>,
    ) -> Self {
        let mut unique = HashMap::new();
        for (address, id) in claims {
            unique
                .entry(address)
                .and_modify(|owner| *owner = None)
                .or_insert(id);
        }
        let owners = unique
            .into_iter()
            .filter_map(|(address, id)| Some((address, id?)))
            .collect();
        Self { revision, owners }
    }
}
