//! What a node's forwarder may do, kept in memory on the node: the AI router with the node's own key, and the active
//! credentials of the Instances the node runs. The Hub sends it as one [`Snapshot`] and then as ordered [`Update`]s, and
//! no request asks the Hub. [`Access`] does not know how either arrives: [`crate::follow`] is the transport.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::SocketAddr,
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{CredentialVerifier, InstanceCredential, Pending};

/// The node's own client key at the AI router. It is never serialized and never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct RouterKey(String);

impl RouterKey {
    /// Wraps the key.
    pub fn new(key: String) -> Self {
        Self(key)
    }

    /// The key itself, for the request to the router.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RouterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RouterKey(..)")
    }
}

/// Where a node sends model requests, and the key it sends them with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Router {
    /// The AI router's base URL, without a trailing slash.
    pub url: String,
    /// The node's own key.
    pub key: RouterKey,
}

/// A [`Router`] on the wire, with the key sealed to the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedRouter {
    /// The AI router's base URL.
    pub url: String,
    /// The node's key, sealed to the node's seal key.
    pub sealed_key: String,
}

/// The place of a message in one Hub process's sequence for all nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// The Hub process. Another process starts another sequence.
    pub hub: Uuid,
    /// Its position, which only grows.
    pub revision: u64,
}

/// A node's complete access state. It replaces everything the node held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Orders the snapshot against the updates.
    pub version: Version,
    /// The Hub's private HTTP origin for the annotation routes. None until the Hub has a serving address.
    pub origin: Option<SocketAddr>,
    /// The AI Router extension is on and set up.
    pub models: bool,
    /// The AI router with the node's key.
    pub router: Option<SealedRouter>,
    /// The node should have a router key and has none yet. The Hub sends it when it exists.
    pub router_pending: bool,
    /// The [`InstanceCredential::digest`] of every active credential, by Instance.
    pub credentials: BTreeMap<i64, String>,
    /// Instances of a macOS node that never got a credential: clones from before the Hub issued them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unissued: BTreeSet<i64>,
    /// Every development Instance the Hub records on this node, whatever its state.
    pub instances: BTreeSet<i64>,
}

/// One change to a node's access state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    /// Orders the update.
    pub version: Version,
    /// What changed.
    pub change: Change,
}

/// What an [`Update`] changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Change {
    /// The node's router or its key.
    Router {
        /// The router the node uses from now on.
        router: SealedRouter,
    },
    /// An Instance got its first credential, or a new one in place of the old.
    Issued {
        /// The Instance.
        instance_id: i64,
        /// The new credential's [`InstanceCredential::digest`].
        digest: String,
    },
    /// An Instance's credential ended: its container is gone.
    Revoked {
        /// The Instance.
        instance_id: i64,
    },
    /// The node should ask for a new [`Snapshot`].
    Resync,
}

/// Whether a presented credential admits its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Admission {
    /// It is this Instance's active credential.
    Admitted(i64),
    /// It names an Instance of this node that never got a credential. This does not authenticate the key.
    Unissued(i64),
    /// It is no active credential of an Instance on this node.
    Refused,
    /// The node holds no state yet, since the agent started while the Hub was away.
    Unavailable,
}

#[derive(Default)]
struct State {
    version: Option<Version>,
    origin: Option<SocketAddr>,
    router: Option<Router>,
    credentials: BTreeMap<i64, String>,
    unissued: BTreeSet<i64>,
    /// Instances whose destroy started on this node, until the Hub confirms that they are gone. Nothing else the Hub
    /// sends admits one again: a destroy that fails leaves a container the Hub still knows.
    evicted: BTreeSet<i64>,
}

/// The node's own copy of its access state. It outlives a lost connection to the Hub, and ends with the agent.
pub struct Access {
    state: Mutex<State>,
    models: watch::Sender<Option<bool>>,
}

impl fmt::Debug for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Access").finish_non_exhaustive()
    }
}

impl Default for Access {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            models: watch::Sender::new(None),
        }
    }
}

/// Opens a sealed router key with the node's seal key. None when it was sealed to another key.
pub type OpenKey<'a> = dyn Fn(&str) -> Option<String> + Send + Sync + 'a;

fn opened(router: SealedRouter, open: &OpenKey<'_>) -> Option<Router> {
    let key = open(&router.sealed_key);
    if key.is_none() {
        tracing::warn!("the node's AI router key does not open with its seal key");
    }
    Some(Router {
        url: router.url,
        key: RouterKey::new(key?),
    })
}

impl Access {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the Hub's complete state. Answers whether the node now has everything it should: a router key can still
    /// be on its way.
    pub fn replace(&self, snapshot: Snapshot, open: &OpenKey<'_>) -> bool {
        let expected = snapshot.router_pending || snapshot.router.is_some();
        let router = snapshot.router.and_then(|router| opened(router, open));
        let complete = router.is_some() || !expected;
        {
            let mut state = self.state();
            state.version = Some(snapshot.version);
            state.origin = snapshot.origin;
            state.router = router;
            state.credentials = snapshot.credentials;
            state.unissued = snapshot.unissued;
            // The Hub no longer records these here, so nothing it sends can admit them again.
            state.evicted.retain(|id| snapshot.instances.contains(id));
        }
        self.models.send_replace(Some(snapshot.models));
        complete
    }

    /// Applies one change. False when it does not follow the state the node holds, which then needs a new snapshot.
    pub fn apply(&self, update: Update, open: &OpenKey<'_>) -> bool {
        let mut state = self.state();
        let Some(current) = state.version.filter(|v| v.hub == update.version.hub) else {
            return false;
        };
        if update.version.revision <= current.revision {
            // The snapshot already holds it.
            return true;
        }
        state.version = Some(update.version);
        match update.change {
            Change::Router { router } => {
                let Some(router) = opened(router, open) else {
                    return false;
                };
                state.router = Some(router);
            }
            Change::Issued {
                instance_id,
                digest,
            } => {
                state.unissued.remove(&instance_id);
                state.credentials.insert(instance_id, digest);
            }
            Change::Revoked { instance_id } => {
                state.unissued.remove(&instance_id);
                state.credentials.remove(&instance_id);
                state.evicted.remove(&instance_id);
            }
            Change::Resync => return false,
        }
        true
    }

    /// Refuses the Instance from now on, whatever the Hub still sends: its destroy started on this node.
    pub fn evict(&self, instance_id: i64) {
        self.state().evicted.insert(instance_id);
    }

    /// Ends an [`evict`](Self::evict). Only a create or an import of this Instance that succeeded here may call it, never
    /// a reconciliation: that also reaches the container a failed destroy left.
    pub fn readmit(&self, instance_id: i64) {
        self.state().evicted.remove(&instance_id);
    }

    /// Whether `credential` admits a request.
    pub fn admit(&self, credential: &InstanceCredential) -> Admission {
        let state = self.state();
        if state.version.is_none() {
            return Admission::Unavailable;
        }
        let Some(id) = credential
            .instance_id()
            .filter(|id| !state.evicted.contains(id))
        else {
            return Admission::Refused;
        };
        // Digests of random secrets: the time this comparison takes says nothing about a secret.
        match state.credentials.get(&id) {
            Some(digest) if *digest == credential.digest() => Admission::Admitted(id),
            None if state.unissued.contains(&id) => Admission::Unissued(id),
            _ => Admission::Refused,
        }
    }

    /// The Hub's origin for annotations, and the AI router.
    pub fn upstreams(&self) -> (Option<SocketAddr>, Option<Router>) {
        let state = self.state();
        (state.origin, state.router.clone())
    }

    /// Whether the fleet serves models: None until the first snapshot. Every snapshot notifies, also an equal one.
    pub fn models(&self) -> watch::Receiver<Option<bool>> {
        self.models.subscribe()
    }

    /// Whether model requests are served. A node without a snapshot does not know that they are off.
    pub fn serves_models(&self) -> bool {
        *self.models.borrow() != Some(false)
    }
}

impl CredentialVerifier for std::sync::Arc<Access> {
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, Admission> {
        Box::pin(std::future::ready(self.admit(credential)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const HUB: Uuid = Uuid::from_u128(1);

    pub(crate) fn key(id: i64, letter: char) -> InstanceCredential {
        InstanceCredential::new(format!("instance-{id}.{}", letter.to_string().repeat(43)))
    }

    pub(crate) fn snapshot(revision: u64, credentials: &[&InstanceCredential]) -> Snapshot {
        Snapshot {
            version: Version { hub: HUB, revision },
            origin: None,
            models: true,
            router: None,
            router_pending: false,
            credentials: credentials
                .iter()
                .map(|key| (key.instance_id().unwrap(), key.digest()))
                .collect(),
            unissued: BTreeSet::new(),
            instances: credentials
                .iter()
                .filter_map(|key| key.instance_id())
                .collect(),
        }
    }

    fn update(revision: u64, change: Change) -> Update {
        Update {
            version: Version { hub: HUB, revision },
            change,
        }
    }

    fn open(sealed: &str) -> Option<String> {
        sealed.strip_prefix("sealed:").map(str::to_owned)
    }

    fn sealed(key: &str) -> SealedRouter {
        SealedRouter {
            url: "https://router.test".into(),
            sealed_key: key.into(),
        }
    }

    #[test]
    fn a_credential_is_admitted_only_while_the_node_holds_it() {
        let access = Access::default();
        let (first, second) = (key(7, 'A'), key(7, 'B'));
        assert_eq!(access.admit(&first), Admission::Unavailable);
        assert!(access.replace(snapshot(5, &[&first]), &open));
        assert_eq!(access.admit(&first), Admission::Admitted(7));
        assert_eq!(access.admit(&second), Admission::Refused);
        assert_eq!(access.admit(&key(8, 'A')), Admission::Refused);

        // A rotation replaces the credential, and a revocation ends it.
        let issued = |key: &InstanceCredential| Change::Issued {
            instance_id: 7,
            digest: key.digest(),
        };
        assert!(access.apply(update(6, issued(&second)), &open));
        assert_eq!(access.admit(&first), Admission::Refused);
        assert_eq!(access.admit(&second), Admission::Admitted(7));
        assert!(access.apply(update(7, Change::Revoked { instance_id: 7 }), &open));
        assert_eq!(access.admit(&second), Admission::Refused);

        // An update from before the snapshot changes nothing, and one from another Hub process asks for a snapshot.
        assert!(access.apply(update(6, issued(&second)), &open));
        assert_eq!(access.admit(&second), Admission::Refused);
        let mut foreign = update(99, issued(&second));
        foreign.version.hub = Uuid::from_u128(2);
        assert!(!access.apply(foreign, &open));
        assert_eq!(access.admit(&second), Admission::Refused);
    }

    /// Neither an update nor a whole snapshot that the Hub sent before it knew of the destroy admits the Instance again.
    #[test]
    fn a_destroyed_instance_stays_refused_whatever_arrives_late() {
        let access = Access::default();
        let (gone, sibling) = (key(7, 'A'), key(8, 'A'));
        access.replace(snapshot(1, &[&gone, &sibling]), &open);
        access.evict(7);
        assert_eq!(access.admit(&gone), Admission::Refused);
        let late = Change::Issued {
            instance_id: 7,
            digest: gone.digest(),
        };
        assert!(access.apply(update(2, late), &open));
        assert_eq!(access.admit(&gone), Admission::Refused);
        access.replace(snapshot(3, &[&gone, &sibling]), &open);
        assert_eq!(access.admit(&gone), Admission::Refused);
        assert_eq!(access.admit(&sibling), Admission::Admitted(8));
        // An Instance that moved back to this node is provisioned here again.
        access.readmit(7);
        assert_eq!(access.admit(&gone), Admission::Admitted(7));
    }

    /// The Hub leaves a credential out while it destroys the Instance and lists it again when that failed. Only its word
    /// that the Instance is gone ends the eviction, so the list never grows without end.
    #[test]
    fn an_eviction_lasts_until_the_hub_no_longer_records_the_instance() {
        let access = Access::default();
        let (failed, moved, revoked) = (key(7, 'A'), key(8, 'A'), key(9, 'A'));
        access.replace(snapshot(1, &[&failed, &moved, &revoked]), &open);
        for id in [7, 8, 9] {
            access.evict(id);
        }
        // 7 is being destroyed, 8 is gone from this node.
        let mut destroying = snapshot(2, &[&revoked]);
        destroying.instances.insert(7);
        access.replace(destroying, &open);
        assert_eq!(access.state().evicted, [7, 9].into());
        // The destroy of 7 failed: the Hub serves its credential again, and this node still refuses it.
        access.replace(snapshot(3, &[&failed, &revoked]), &open);
        let again = Change::Issued {
            instance_id: 7,
            digest: failed.digest(),
        };
        assert!(access.apply(update(4, again), &open));
        assert_eq!(access.admit(&failed), Admission::Refused);
        assert!(access.apply(update(5, Change::Revoked { instance_id: 9 }), &open));
        assert_eq!(access.state().evicted, [7].into());
        assert!(!access.apply(update(6, Change::Resync), &open));
        access.replace(snapshot(7, &[]), &open);
        assert!(access.state().evicted.is_empty());
        assert_eq!(access.admit(&failed), Admission::Refused);
    }

    #[test]
    fn the_router_key_opens_from_its_seal_and_is_never_printed() {
        let access = Access::default();
        let mut waiting = snapshot(1, &[]);
        waiting.router_pending = true;
        assert!(!access.replace(waiting, &open), "the key is on its way");
        let router = Change::Router {
            router: sealed("sealed:node-secret"),
        };
        assert!(access.apply(update(2, router), &open));
        let (_, router) = access.upstreams();
        let router = router.unwrap();
        assert_eq!(router.key.expose(), "node-secret");
        assert!(!format!("{router:?} {access:?}").contains("node-secret"));

        // A key sealed to another node never replaces the working one, and asks for a new snapshot.
        let foreign = Change::Router {
            router: sealed("for another node"),
        };
        assert!(!access.apply(update(3, foreign), &open));
        assert_eq!(access.upstreams().1, Some(router));
        let mut unreadable = snapshot(4, &[]);
        unreadable.router = Some(sealed("for another node"));
        assert!(!access.replace(unreadable, &open));
        assert_eq!(access.upstreams().1, None);
    }

    #[test]
    fn an_unissued_instance_is_named_but_not_admitted_until_it_gets_a_credential() {
        let access = Access::default();
        let mut mac = snapshot(1, &[]);
        mac.unissued.insert(7);
        access.replace(mac, &open);
        assert_eq!(access.admit(&key(7, 'A')), Admission::Unissued(7));
        let first = Change::Issued {
            instance_id: 7,
            digest: key(7, 'B').digest(),
        };
        assert!(access.apply(update(2, first), &open));
        assert_eq!(access.admit(&key(7, 'A')), Admission::Refused);
    }
}
