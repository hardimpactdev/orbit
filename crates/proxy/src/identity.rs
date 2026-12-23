//! Bridge ownership shared by the internet proxy and the services forwarder.

use std::{
    collections::HashMap,
    fs::{File, TryLockError},
    io::Read as _,
    net::{IpAddr, Ipv4Addr},
    path::Path,
    time::Duration,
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

/// Allow a restarting agent to subscribe and complete a cold inventory.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Wait only for an unavailable snapshot. A current list without a unique
/// owner is authoritative, even if an Instance is still acquiring its lease.
pub async fn resolve(directory: &Path, peer: IpAddr) -> Identity {
    let IpAddr::V4(address) = peer else {
        return Identity::Unknown;
    };
    tokio::time::timeout(SNAPSHOT_WAIT, async {
        loop {
            let directory = directory.to_owned();
            if let Ok(Some(identity)) =
                tokio::task::spawn_blocking(move || lookup(&directory, address)).await
            {
                return identity;
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    })
    .await
    .unwrap_or(Identity::Unavailable)
}

fn lookup(directory: &Path, address: Ipv4Addr) -> Option<Identity> {
    let list: OwnerList =
        serde_json::from_slice(&std::fs::read(directory.join("owners.json")).ok()?).ok()?;
    validate(directory, address, &list)
}

// Open the marker after reading the list. A replacement in between must
// reject the old bytes even when the new marker is already locked.
fn validate(directory: &Path, address: Ipv4Addr, list: &OwnerList) -> Option<Identity> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn proxy_identity_reader_never_validates_pruned_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owners.json");
        let marker = dir.path().join("owners.revision");
        let address = Ipv4Addr::LOCALHOST;
        let publish = |revision: u64, id| {
            let list = OwnerList::from_claims(revision, [(address, id)]);
            fs::write(&path, serde_json::to_vec(&list).unwrap()).unwrap();
            let next = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            fs::write(next.path(), revision.to_string()).unwrap();
            let file = next.persist(&marker).unwrap();
            file.try_lock().unwrap();
            file
        };
        let old = publish(1, Some(7));
        let sampled = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            validate(dir.path(), address, &sampled),
            Some(Identity::Instance(7))
        );
        let _current = publish(2, None);
        drop(old);
        assert_eq!(validate(dir.path(), address, &sampled), None);
        assert_eq!(lookup(dir.path(), address), Some(Identity::Unknown));
    }
}
