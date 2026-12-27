//! What a node's forwarder may do, kept in memory on the node: the AI router with the node's own key, and the active
//! credentials of the Instances the node runs. The node asks the Hub for all of it as one [`Snapshot`]: when it connects, when
//! the Hub came back, and when the Hub says that something changed. No model request asks the Hub.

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

/// The node's own client key at the AI router. It is never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct RouterKey(String);

/// It travels only inside the message bus's TLS, from the Hub to the one node.
impl Serialize for RouterKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RouterKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self)
    }
}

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Router {
    /// The AI router's base URL, without a trailing slash.
    pub url: String,
    /// The node's own key.
    pub key: RouterKey,
}

/// The place of a snapshot among those one Hub process answered.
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
    /// Orders the snapshots.
    pub version: Version,
    /// The Hub's private HTTP origin for the annotation routes. None until the Hub has a serving address.
    pub origin: Option<SocketAddr>,
    /// The AI Router extension is on and set up.
    pub models: bool,
    /// The AI router with the node's key.
    pub router: Option<Router>,
    /// The node should have a router key and has none yet. The Hub says so when it exists.
    pub router_pending: bool,
    /// The [`InstanceCredential::digest`] of every active credential, by Instance.
    pub credentials: BTreeMap<i64, String>,
    /// Instances of a macOS node that never got a credential: clones from before the Hub issued them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unissued: BTreeSet<i64>,
    /// Every development Instance the Hub records on this node, whatever its state.
    pub instances: BTreeSet<i64>,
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
    instances: BTreeSet<i64>,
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

impl Access {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the Hub's complete state. One that the same Hub answered before the state the node holds changes nothing.
    /// Answers whether the node now has everything it should: a router key can still be on its way.
    pub fn replace(&self, snapshot: Snapshot) -> bool {
        let complete = !snapshot.router_pending;
        let news = {
            let mut state = self.state();
            if state.version.is_some_and(|held| {
                held.hub == snapshot.version.hub && snapshot.version.revision < held.revision
            }) {
                return true;
            }
            // The number of an answer is no news. Only another Hub process may not know what this node did for the last one.
            let news = state
                .version
                .is_none_or(|held| held.hub != snapshot.version.hub)
                || state.origin != snapshot.origin
                || state.router != snapshot.router
                || state.credentials != snapshot.credentials
                || state.unissued != snapshot.unissued
                || state.instances != snapshot.instances;
            state.version = Some(snapshot.version);
            state.origin = snapshot.origin;
            state.router = snapshot.router;
            state.credentials = snapshot.credentials;
            state.unissued = snapshot.unissued;
            // The Hub no longer records these here, so nothing it sends can admit them again.
            state.evicted.retain(|id| snapshot.instances.contains(id));
            state.instances = snapshot.instances;
            news
        };
        self.models.send_if_modified(|models| {
            let switched = models.replace(snapshot.models) != Some(snapshot.models);
            news || switched
        });
        complete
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

    /// Whether the fleet serves models: None until the first snapshot. Every snapshot that says something else than the one
    /// before notifies, and the first one of each Hub process.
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

    #[test]
    fn a_credential_is_admitted_only_while_the_hub_lists_it() {
        let access = Access::default();
        let (first, second) = (key(7, 'A'), key(7, 'B'));
        assert_eq!(access.admit(&first), Admission::Unavailable);
        assert!(access.replace(snapshot(5, &[&first])));
        assert_eq!(access.admit(&first), Admission::Admitted(7));
        assert_eq!(access.admit(&second), Admission::Refused);
        assert_eq!(access.admit(&key(8, 'A')), Admission::Refused);

        // A rotation replaces the credential, and a revocation ends it.
        access.replace(snapshot(6, &[&second]));
        assert_eq!(access.admit(&first), Admission::Refused);
        assert_eq!(access.admit(&second), Admission::Admitted(7));
        access.replace(snapshot(8, &[]));
        assert_eq!(access.admit(&second), Admission::Refused);

        // An answer that was on its way before the revocation brings nothing back. A new Hub counts anew.
        access.replace(snapshot(7, &[&second]));
        assert_eq!(access.admit(&second), Admission::Refused);
        let mut restarted = snapshot(1, &[&first]);
        restarted.version.hub = Uuid::from_u128(2);
        access.replace(restarted);
        assert_eq!(access.admit(&first), Admission::Admitted(7));
    }

    /// No snapshot that the Hub made before it knew of the destroy admits the Instance again.
    #[test]
    fn a_destroyed_instance_stays_refused_whatever_arrives_late() {
        let access = Access::default();
        let (gone, sibling) = (key(7, 'A'), key(8, 'A'));
        access.replace(snapshot(1, &[&gone, &sibling]));
        access.evict(7);
        assert_eq!(access.admit(&gone), Admission::Refused);
        access.replace(snapshot(3, &[&gone, &sibling]));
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
        let (failed, moved) = (key(7, 'A'), key(8, 'A'));
        access.replace(snapshot(1, &[&failed, &moved]));
        access.evict(7);
        access.evict(8);
        // 7 is being destroyed, 8 is gone from this node.
        let mut destroying = snapshot(2, &[]);
        destroying.instances.insert(7);
        access.replace(destroying);
        assert_eq!(access.state().evicted, [7].into());
        // The destroy of 7 failed: the Hub serves its credential again, and this node still refuses it.
        access.replace(snapshot(3, &[&failed]));
        assert_eq!(access.admit(&failed), Admission::Refused);
        access.replace(snapshot(4, &[]));
        assert!(access.state().evicted.is_empty());
        assert_eq!(access.admit(&failed), Admission::Refused);
    }

    /// What the node does after a change asks the Hub again. An answer that says the same must not start it anew.
    #[test]
    fn only_a_snapshot_that_says_something_new_notifies() {
        let access = Access::default();
        let mut models = access.models();
        let mut notified = |snapshot: Snapshot| {
            access.replace(snapshot);
            let notified = models.has_changed().unwrap();
            models.mark_unchanged();
            notified
        };
        let first = key(7, 'A');
        assert!(notified(snapshot(1, &[&first])));
        assert!(!notified(snapshot(2, &[&first])));
        assert!(notified(snapshot(3, &[&key(7, 'B')])), "a rotation");
        let mut clone = snapshot(4, &[&key(7, 'B')]);
        clone.instances.insert(8);
        assert!(notified(clone.clone()), "the first sight of a clone");
        clone.version.revision = 5;
        clone.models = false;
        assert!(notified(clone.clone()));
        clone.version.revision = 6;
        assert!(!notified(clone.clone()));
        clone.version.hub = Uuid::from_u128(2);
        assert!(notified(clone), "another Hub process");
    }

    #[test]
    fn a_disabled_switch_stays_off_until_a_newer_snapshot() {
        let access = Access::default();
        assert!(
            access.serves_models(),
            "a node that knows nothing does not know that they are off"
        );
        let mut off = snapshot(2, &[]);
        off.models = false;
        access.replace(off);
        access.replace(snapshot(1, &[]));
        assert!(!access.serves_models());
        access.replace(snapshot(3, &[]));
        assert!(access.serves_models());
    }

    #[test]
    fn the_router_key_is_never_printed() {
        let access = Access::default();
        let mut state = snapshot(1, &[]);
        state.router_pending = true;
        assert!(!access.replace(state.clone()), "the key is on its way");
        state.version.revision = 2;
        state.router_pending = false;
        state.router = Some(Router {
            url: "https://router.test".into(),
            key: RouterKey::new("node-secret".into()),
        });
        let sent = serde_json::to_vec(&state).unwrap();
        assert!(!format!("{state:?}").contains("node-secret"));
        assert!(access.replace(serde_json::from_slice(&sent).unwrap()));
        let router = access.upstreams().1.unwrap();
        assert_eq!(router.key.expose(), "node-secret");
        assert!(!format!("{router:?} {access:?}").contains("node-secret"));
    }

    #[test]
    fn an_unissued_instance_is_named_but_not_admitted_until_it_gets_a_credential() {
        let access = Access::default();
        let mut mac = snapshot(1, &[]);
        mac.unissued.insert(7);
        access.replace(mac);
        assert_eq!(access.admit(&key(7, 'A')), Admission::Unissued(7));
        access.replace(snapshot(2, &[&key(7, 'B')]));
        assert_eq!(access.admit(&key(7, 'A')), Admission::Refused);
    }
}
