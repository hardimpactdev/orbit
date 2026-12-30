//! Bridge ownership shared by the internet proxy and the services forwarder.

use std::{
    collections::{BTreeMap, HashMap},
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
    /// The only address of the container the agent is building an image in, for that build only. The proxy and the
    /// agent restart separately, so either can read a list from before this field: it then names no builder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<Ipv4Addr>,
    /// The owned addresses that may use the node's compiler cache on the services door, each with the domain whose
    /// entries it shares. A list from before this field names nobody.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sccache_peers: BTreeMap<Ipv4Addr, SccacheDomain>,
}

/// Which development containers trust what each other compiled. No domain reads or changes another's entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SccacheDomain {
    /// Development containers without guest restrictions.
    Unrestricted,
    /// Restricted clones: the Instances of tasks and Schedule runs.
    Restricted,
}

/// The container that owns a bridge address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Owner {
    /// The container of this Instance ID.
    Instance(u64),
    /// The container of the running image build.
    Builder,
}

/// The source of a request, independent of any guest-supplied headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Identity {
    /// The current Instance ID.
    Instance(u64),
    /// The host's running image build. It has no Instance, so it reaches public destinations and no Orbit service.
    Builder,
    /// No unique owner.
    Unknown,
    /// No current, readable inventory.
    Unavailable,
}

/// Whether a peer may use the node's compiler cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SccacheAccess {
    /// The one container at this address may read and write the entries of this domain.
    Allowed(SccacheDomain),
    /// The current list does not name the address.
    Denied,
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
    current(directory, move |list| list.identity(address))
        .await
        .unwrap_or(Identity::Unavailable)
}

/// Whether `peer` may use the compiler cache, by the same live list and with the same wait as [`resolve`].
pub async fn resolve_sccache(directory: &Path, peer: IpAddr) -> SccacheAccess {
    let IpAddr::V4(address) = peer else {
        return SccacheAccess::Denied;
    };
    current(directory, move |list| list.sccache_access(address))
        .await
        .unwrap_or(SccacheAccess::Unavailable)
}

/// What `read` finds in the current list, or `None` when none became current in time.
async fn current<T: Send + 'static>(
    directory: &Path,
    read: impl Fn(&OwnerList) -> T + Copy + Send + 'static,
) -> Option<T> {
    tokio::time::timeout(SNAPSHOT_WAIT, async {
        loop {
            let directory = directory.to_owned();
            if let Ok(Some(list)) = tokio::task::spawn_blocking(move || lookup(&directory)).await {
                return read(&list);
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    })
    .await
    .ok()
}

fn lookup(directory: &Path) -> Option<OwnerList> {
    let list: OwnerList =
        serde_json::from_slice(&std::fs::read(directory.join("owners.json")).ok()?).ok()?;
    is_current(directory, &list).then_some(list)
}

// Open the marker after reading the list. A replacement in between must
// reject the old bytes even when the new marker is already locked.
fn is_current(directory: &Path, list: &OwnerList) -> bool {
    let Ok(mut marker) = File::open(directory.join("owners.revision")) else {
        return false;
    };
    let mut revision = String::new();
    // Only the subscriber holds an exclusive lock, and only on the exact
    // revision it published. Concurrent readers never block one another.
    marker.read_to_string(&mut revision).is_ok()
        && list.revision != 0
        && revision.parse() == Ok(list.revision)
        && matches!(marker.try_lock_shared(), Err(TryLockError::WouldBlock))
}

impl OwnerList {
    fn identity(&self, address: Ipv4Addr) -> Identity {
        match self.owners.get(&address) {
            Some(&id) => Identity::Instance(id),
            None if self.builder == Some(address) => Identity::Builder,
            None => Identity::Unknown,
        }
    }

    /// An address without a single Instance as its owner is never a peer, whatever the list names.
    fn sccache_access(&self, address: Ipv4Addr) -> SccacheAccess {
        match self.sccache_peers.get(&address) {
            Some(&domain) if self.owners.contains_key(&address) => SccacheAccess::Allowed(domain),
            _ => SccacheAccess::Denied,
        }
    }

    /// An address claimed by multiple containers or by one without an owner is unknown. So is every address of a
    /// builder that claims more than one.
    pub fn from_claims(
        revision: u64,
        claims: impl IntoIterator<Item = (Ipv4Addr, Option<Owner>)>,
    ) -> Self {
        let mut builders = 0;
        let mut unique = HashMap::new();
        for (address, owner) in claims {
            builders += usize::from(owner == Some(Owner::Builder));
            unique
                .entry(address)
                .and_modify(|held| *held = None)
                .or_insert(owner);
        }
        let mut list = Self {
            revision,
            owners: HashMap::new(),
            builder: None,
            sccache_peers: BTreeMap::new(),
        };
        for (address, owner) in unique {
            match owner {
                Some(Owner::Instance(id)) => {
                    list.owners.insert(address, id);
                }
                Some(Owner::Builder) if builders == 1 => list.builder = Some(address),
                Some(Owner::Builder) | None => {}
            }
        }
        list
    }

    /// Opens the compiler cache to those of `peers` whose address a single Instance owns.
    #[must_use]
    pub fn with_sccache_peers(
        mut self,
        peers: impl IntoIterator<Item = (Ipv4Addr, SccacheDomain)>,
    ) -> Self {
        self.sccache_peers = peers
            .into_iter()
            .filter(|(address, _)| self.owners.contains_key(address))
            .collect();
        self
    }

    /// Drops every address of `owner`.
    pub fn remove(&mut self, owner: Owner) {
        match owner {
            Owner::Instance(id) => self.owners.retain(|_, held| *held != id),
            Owner::Builder => self.builder = None,
        }
        let owners = &self.owners;
        self.sccache_peers
            .retain(|address, _| owners.contains_key(address));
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
        let publish = |revision: u64, owner| {
            let list = OwnerList::from_claims(revision, [(address, owner)]);
            fs::write(&path, serde_json::to_vec(&list).unwrap()).unwrap();
            let next = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            fs::write(next.path(), revision.to_string()).unwrap();
            let file = next.persist(&marker).unwrap();
            file.try_lock().unwrap();
            file
        };
        let old = publish(1, Some(Owner::Instance(7)));
        let sampled: OwnerList = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(is_current(dir.path(), &sampled));
        assert_eq!(sampled.identity(address), Identity::Instance(7));
        let _current = publish(2, None);
        drop(old);
        assert!(!is_current(dir.path(), &sampled));
        assert_eq!(
            lookup(dir.path()).unwrap().identity(address),
            Identity::Unknown
        );
    }

    #[test]
    fn only_a_single_owner_is_an_sccache_peer() {
        use SccacheDomain::{Restricted, Unrestricted};
        let ip = |last| Ipv4Addr::new(10, 1, 0, last);
        let list = OwnerList::from_claims(
            1,
            [
                (ip(4), Some(Owner::Instance(7))),
                (ip(5), Some(Owner::Instance(8))),
                (ip(5), Some(Owner::Instance(9))),
                (ip(6), Some(Owner::Builder)),
                (ip(7), None),
                (ip(8), Some(Owner::Instance(10))),
                (ip(9), Some(Owner::Instance(11))),
            ],
        );
        let mut list = list.with_sccache_peers(
            (4..8)
                .map(|last| (ip(last), Restricted))
                .chain([(ip(9), Unrestricted)]),
        );
        assert_eq!(
            list.sccache_peers,
            BTreeMap::from([(ip(4), Restricted), (ip(9), Unrestricted)])
        );
        for (last, access) in [
            (4, SccacheAccess::Allowed(Restricted)),
            (5, SccacheAccess::Denied),
            (6, SccacheAccess::Denied),
            (7, SccacheAccess::Denied),
            (8, SccacheAccess::Denied),
            (9, SccacheAccess::Allowed(Unrestricted)),
        ] {
            assert_eq!(list.sccache_access(ip(last)), access, "{last}");
        }
        // A list that names an address nobody owns opens nothing to it.
        list.sccache_peers.insert(ip(7), Unrestricted);
        assert_eq!(list.sccache_access(ip(7)), SccacheAccess::Denied);
        list.sccache_peers.remove(&ip(7));
        list.remove(Owner::Instance(7));
        assert_eq!(
            list.sccache_peers,
            BTreeMap::from([(ip(9), Unrestricted)]),
            "an owner takes only its own peers along"
        );
    }

    #[test]
    fn a_list_from_before_the_compiler_cache_names_no_peer() {
        let old: OwnerList =
            serde_json::from_str(r#"{"revision":1,"owners":{"10.1.0.4":7}}"#).unwrap();
        assert!(old.sccache_peers.is_empty());
        assert_eq!(
            old.sccache_access(Ipv4Addr::new(10, 1, 0, 4)),
            SccacheAccess::Denied
        );
        // An older proxy reads a list without peers unchanged.
        assert!(!serde_json::to_string(&old).unwrap().contains("sccache"));
    }

    #[tokio::test(start_paused = true)]
    async fn sccache_access_needs_the_live_list() {
        let dir = tempfile::tempdir().unwrap();
        let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let list = OwnerList::from_claims(3, [(Ipv4Addr::LOCALHOST, Some(Owner::Instance(7)))])
            .with_sccache_peers([(Ipv4Addr::LOCALHOST, SccacheDomain::Restricted)]);
        fs::write(
            dir.path().join("owners.json"),
            serde_json::to_vec(&list).unwrap(),
        )
        .unwrap();
        fs::write(dir.path().join("owners.revision"), "3").unwrap();
        assert_eq!(
            resolve_sccache(dir.path(), peer).await,
            SccacheAccess::Unavailable,
            "nobody holds the revision"
        );
        let marker = File::open(dir.path().join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        assert_eq!(
            resolve_sccache(dir.path(), peer).await,
            SccacheAccess::Allowed(SccacheDomain::Restricted)
        );
        assert_eq!(
            resolve_sccache(dir.path(), "::1".parse().unwrap()).await,
            SccacheAccess::Denied
        );
    }
}
