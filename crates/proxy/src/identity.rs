//! Bridge ownership shared by the internet proxy and the services forwarder.

use std::{
    collections::HashMap,
    fs::{File, TryLockError},
    io::Read as _,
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
    let directory = directory.to_owned();
    tokio::task::spawn_blocking(move || lookup(&directory, address))
        .await
        .ok()
        .flatten()
        .unwrap_or(Identity::Unavailable)
}

fn lookup(directory: &Path, address: Ipv4Addr) -> Option<Identity> {
    let list: OwnerList =
        serde_json::from_slice(&std::fs::read(directory.join("owners.json")).ok()?).ok()?;
    let mut marker = File::open(directory.join("owners.revision")).ok()?;
    let mut revision = String::new();
    marker.read_to_string(&mut revision).ok()?;
    // Only the subscriber holds an exclusive lock, and only on the exact
    // revision it published. Concurrent readers never block one another.
    if list.revision == 0
        || revision.parse() != Ok(list.revision)
        || !matches!(marker.try_lock_shared(), Err(TryLockError::WouldBlock))
    {
        return None;
    }
    Some(
        list.owners
            .get(&address)
            .copied()
            .map_or(Identity::Unknown, Identity::Instance),
    )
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
