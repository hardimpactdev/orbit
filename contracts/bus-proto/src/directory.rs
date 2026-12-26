//! The directory: who may connect and what each may do. The Hub owns it and gives the bus every version. The bus keeps
//! the last one on disk and decides with it alone, also while the Hub is away.
//!
//! A [`Stamp`] names one version. Versions only go up, and one version has one content. The Hub sends either the whole
//! directory or the [`Changes`] since the version the bus holds ([`Update`], in postcard, as the payload of
//! [`Open::SyncDirectory`](crate::stream::Open::SyncDirectory)). A bus that misses a version asks for the whole one.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::principal::Principal;
use crate::subject;

/// SHA-256 of a certificate's DER.
pub type CertificateDigest = [u8; 32];
/// An Ed25519 public key.
pub type PublicKey = [u8; 32];

/// One version of the directory. They compare by epoch, then version; the digest tells whether two are the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    /// Grows when the Hub is restored from a backup, so no version of before counts.
    pub fleet_epoch: u64,
    /// Grows with every change.
    pub version: u64,
    /// SHA-256 of the directory's content.
    pub sha256: [u8; 32],
}

impl Stamp {
    /// What orders two stamps.
    #[must_use]
    pub const fn order(&self) -> (u64, u64) {
        (self.fleet_epoch, self.version)
    }
}

/// What a principal may do, as patterns of subjects. The keys of retained documents are subjects too.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acl {
    /// The subjects it may publish to, call and open logs on, and the documents it may write.
    pub publish: Vec<String>,
    /// The subjects it may subscribe to and serve, and the documents it may read. [`PRESENCE`] lets it watch the nodes.
    pub subscribe: Vec<String>,
}

/// The subject whose subscription right allows watching which nodes are online.
pub const PRESENCE: &str = "bus.presence";

impl Acl {
    /// Whether it may write to `subject`.
    #[must_use]
    pub fn may_publish(&self, subject: &str) -> bool {
        self.publish.iter().any(|own| subject::covers(own, subject))
    }

    /// Whether it may read everything `pattern` matches.
    #[must_use]
    pub fn may_subscribe(&self, pattern: &str) -> bool {
        self.subscribe
            .iter()
            .any(|own| subject::covers(own, pattern))
    }
}

/// Everybody the bus knows, besides the Hub.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directory {
    /// See [`Stamp::fleet_epoch`].
    pub fleet_epoch: u64,
    /// See [`Stamp::version`].
    pub version: u64,
    /// Who may connect. Who is not here is revoked.
    pub principals: BTreeMap<Principal, Acl>,
    /// Certificates that prove nothing any more, also the Hub's own.
    pub revoked_certificates: BTreeSet<CertificateDigest>,
    /// The Hub's public keys that sign tickets.
    pub hub_keys: BTreeSet<PublicKey>,
}

/// What changed from one version to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    /// The version the changes apply to.
    pub base: Stamp,
    /// New principals, and those with new rights.
    pub set: BTreeMap<Principal, Acl>,
    /// Principals that are revoked.
    pub remove: BTreeSet<Principal>,
    /// Certificates that are revoked as well.
    pub revoke_certificates: BTreeSet<CertificateDigest>,
    /// The Hub's keys, when they changed.
    pub hub_keys: Option<BTreeSet<PublicKey>>,
}

/// A new version of the directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Update {
    /// All of it.
    Snapshot(Directory),
    /// The difference from the version before.
    Changes(Changes),
}

impl Directory {
    /// The next version, with `changes`.
    #[must_use]
    pub fn with(&self, changes: Changes) -> Self {
        let mut next = self.clone();
        next.version += 1;
        next.principals.extend(changes.set);
        next.principals
            .retain(|principal, _| !changes.remove.contains(principal));
        next.revoked_certificates
            .extend(changes.revoke_certificates);
        next.hub_keys = changes.hub_keys.unwrap_or(next.hub_keys);
        next
    }

    /// The version's stamp.
    #[cfg(feature = "authority")]
    #[must_use]
    pub fn stamp(&self) -> Stamp {
        use sha2::{Digest as _, Sha256};
        // The maps are sorted, so one content has one encoding. Encoding into memory cannot fail.
        let content = postcard::to_allocvec(self).unwrap_or_default();
        Stamp {
            fleet_epoch: self.fleet_epoch,
            version: self.version,
            sha256: Sha256::new()
                .chain_update(b"orbit-bus-directory:v1\0")
                .chain_update(content)
                .finalize()
                .into(),
        }
    }
}

/// Reads a value of this crate that travels in a payload or a file.
///
/// # Errors
/// [`FrameError::Malformed`](crate::FrameError::Malformed).
pub fn from_bytes<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, crate::FrameError> {
    postcard::from_bytes(bytes).map_err(|_| crate::FrameError::Malformed)
}

/// Writes a value of this crate that travels in a payload or a file.
///
/// # Errors
/// [`FrameError::Malformed`](crate::FrameError::Malformed).
pub fn to_bytes(value: &impl Serialize) -> Result<Vec<u8>, crate::FrameError> {
    postcard::to_allocvec(value).map_err(|_| crate::FrameError::Malformed)
}

#[cfg(all(test, feature = "authority"))]
mod tests {
    use super::*;

    #[test]
    fn changes_make_the_next_version_and_every_part_counts_in_the_digest() {
        let node = |name: &str| Principal::Node(name.into());
        let first = Directory {
            fleet_epoch: 1,
            version: 4,
            principals: BTreeMap::from([(node("a"), Acl::default()), (node("b"), Acl::default())]),
            hub_keys: BTreeSet::from([[1; 32]]),
            ..Directory::default()
        };
        let changes = Changes {
            base: first.stamp(),
            set: BTreeMap::from([(node("c"), Acl::default())]),
            remove: BTreeSet::from([node("a")]),
            revoke_certificates: BTreeSet::from([[9; 32]]),
            hub_keys: None,
        };
        let next = first.with(changes);
        assert_eq!(next.stamp().order(), (1, 5));
        assert!(next.principals.keys().eq([&node("b"), &node("c")]));
        assert_eq!(next.hub_keys, first.hub_keys);
        let other = Directory {
            hub_keys: BTreeSet::new(),
            ..next.clone()
        };
        assert_ne!(other.stamp().sha256, next.stamp().sha256);
        let read: Directory = from_bytes(&to_bytes(&next).unwrap()).unwrap();
        assert_eq!(read.stamp(), next.stamp());
    }
}
