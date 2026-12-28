//! What a node needs to send its Instances' model requests straight to the AI router: the router with the node's own key,
//! and the digests of its Instances' active credentials. The Hub sends it as one [`AccessState`] and then as ordered
//! [`AccessUpdate`]s ([`crate::follow_access`]). [`Access`] holds it in memory only.
//!
//! A node without a router key serves no model request, and the Hub relays none for it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::SocketAddr,
    sync::{Mutex, MutexGuard, PoisonError},
};

use hyper::{Uri, header::HeaderValue};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{CredentialDecision, InstanceCredential, Pending};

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
pub struct AccessVersion {
    /// The Hub process. Another process starts another sequence.
    pub hub: Uuid,
    /// Its position, which only grows.
    pub revision: u64,
}

/// An Instance's active credential as its node holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldCredential {
    /// The [`InstanceCredential::digest`].
    pub digest: String,
    /// Always false from this Hub. An agent of the previous release does not decode a credential without it.
    #[serde(default)]
    pub guarded: bool,
}

/// A node's complete access state. It replaces everything the node held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessState {
    /// Orders the state against the updates.
    pub version: AccessVersion,
    /// The Hub's private HTTP origin, for the annotation and device routes. A Hub of the previous release does not send
    /// it.
    #[serde(default)]
    pub origin: Option<SocketAddr>,
    /// The AI router with the node's key.
    pub router: Option<SealedRouter>,
    /// The node should have a router key and has none yet. The Hub sends it when it exists.
    pub router_pending: bool,
    /// Every active credential, by Instance.
    pub credentials: BTreeMap<i64, HeldCredential>,
    /// Instances of a macOS node that never got a credential: clones from before the Hub issued them. The value is false
    /// from this Hub, and no node reads it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unissued: BTreeMap<i64, bool>,
    /// Every development Instance the Hub records on this node, whatever its state.
    pub instances: BTreeSet<i64>,
}

/// One change to a node's access state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessUpdate {
    /// Orders the update.
    pub version: AccessVersion,
    /// What changed.
    pub change: AccessChange,
}

/// What an [`AccessUpdate`] changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AccessChange {
    /// The node's router or its key.
    Router {
        /// The router the node uses from now on.
        router: SealedRouter,
    },
    /// An Instance got its first credential, or a new one in place of the old.
    Issued {
        /// The Instance.
        instance_id: i64,
        /// The new credential.
        credential: HeldCredential,
    },
    /// An Instance got or lost its guard tag. Only a Hub of the previous release sends it, and it changes nothing.
    Tagged {
        /// The Instance.
        instance_id: i64,
        /// The tag from now on.
        guarded: bool,
    },
    /// An Instance's credential ended.
    Revoked {
        /// The Instance.
        instance_id: i64,
    },
    /// The node should ask for a new [`AccessState`].
    Resync,
}

/// What a node does with a model request that presents a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Upstream {
    /// The node admitted the credential and sends the request to the AI router itself, with its own key.
    Direct(Router),
    /// The node admitted the credential and has no router key yet.
    Unrouted,
    /// The node refused the credential, or could not tell.
    Refused(CredentialDecision),
}

/// The node's own answer for a model request: [`Access`], or the agent that holds it.
pub trait Upstreams: Send + Sync {
    /// Where a request that presents `credential` goes at this moment.
    fn upstream<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, Upstream>;
}

#[derive(Default)]
struct State {
    version: Option<AccessVersion>,
    origin: Option<SocketAddr>,
    router: Option<Router>,
    credentials: BTreeMap<i64, HeldCredential>,
    unissued: BTreeMap<i64, bool>,
    /// Instances whose destroy started on this node, until the Hub confirms that they are gone. Nothing else the Hub
    /// sends admits one again: a destroy that fails leaves a container the Hub still knows.
    evicted: BTreeSet<i64>,
}

/// The node's own copy of its access state. It ends with the agent, and with the connection it came over.
pub struct Access {
    state: Mutex<State>,
    ready: watch::Sender<bool>,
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
            ready: watch::Sender::new(false),
        }
    }
}

/// Opens a sealed router key with the node's seal key. None when it was sealed to another key.
pub type OpenKey<'a> = dyn Fn(&str) -> Option<String> + Send + Sync + 'a;

/// The router a node can really use: its key opens and fits a header, and its URL names an HTTP server.
fn opened(router: SealedRouter, open: &OpenKey<'_>) -> Option<Router> {
    let key = open(&router.sealed_key).filter(|key| HeaderValue::from_str(key).is_ok());
    let usable = router.url.parse::<Uri>().is_ok_and(|url| {
        url.authority().is_some() && matches!(url.scheme_str(), Some("http" | "https"))
    });
    if key.is_none() || !usable {
        tracing::warn!("the node cannot use the AI router key the Hub sent");
        return None;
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

    /// Runs `change` and then tells [`Self::ready`] whether a router is loaded. Both under the lock, so the last word is
    /// that of the last change.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self.state();
        let result = change(&mut state);
        let loaded = state.router.is_some();
        self.ready
            .send_if_modified(|ready| std::mem::replace(ready, loaded) != loaded);
        result
    }

    /// Takes the Hub's complete state. Answers whether the node now has everything it should: a router key can still
    /// be on its way.
    pub fn replace(&self, next: AccessState, open: &OpenKey<'_>) -> bool {
        let expected = next.router_pending || next.router.is_some();
        let router = next.router.and_then(|router| opened(router, open));
        self.change(|state| {
            let complete = router.is_some() || !expected;
            state.version = Some(next.version);
            state.origin = next.origin;
            state.router = router;
            state.credentials = next.credentials;
            state.unissued = next.unissued;
            // The Hub no longer records these here, so nothing it sends can admit them again.
            state.evicted.retain(|id| next.instances.contains(id));
            complete
        })
    }

    /// Applies one change. False when it does not follow the state the node holds, which then needs a new
    /// [`AccessState`].
    pub fn apply(&self, update: AccessUpdate, open: &OpenKey<'_>) -> bool {
        self.change(|state| {
            let Some(current) = state.version.filter(|v| v.hub == update.version.hub) else {
                return false;
            };
            if update.version.revision <= current.revision {
                // The complete state already holds it.
                return true;
            }
            state.version = Some(update.version);
            match update.change {
                AccessChange::Router { router } => {
                    // A key this node cannot use may stand for one that already ended, so the old one goes too.
                    state.router = opened(router, open);
                    state.router.is_some()
                }
                AccessChange::Issued {
                    instance_id,
                    credential,
                } => {
                    state.unissued.remove(&instance_id);
                    state.credentials.insert(instance_id, credential);
                    true
                }
                AccessChange::Tagged { .. } => true,
                AccessChange::Revoked { instance_id } => {
                    state.unissued.remove(&instance_id);
                    state.credentials.remove(&instance_id);
                    true
                }
                AccessChange::Resync => false,
            }
        })
    }

    /// Drops what the Hub sent, since the connection that keeps it current is gone: a key rotation or a revocation can
    /// pass unseen now. What this node decided itself stays.
    pub fn forget(&self) {
        self.change(|state| {
            *state = State {
                evicted: std::mem::take(&mut state.evicted),
                ..State::default()
            };
        });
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

    /// The Hub's private HTTP origin, when the Hub said it.
    pub fn origin(&self) -> Option<SocketAddr> {
        self.state().origin
    }

    /// Where a request that presents `credential` goes. `placeholder` tells whether the credential is the one a clone got
    /// before the Hub issued any; it counts only while the Hub lists that Instance as never issued.
    pub fn upstream(
        &self,
        credential: &InstanceCredential,
        placeholder: impl FnOnce(i64) -> bool,
    ) -> Upstream {
        let state = self.state();
        let Some(id) = credential.instance_id() else {
            return Upstream::Refused(CredentialDecision::Unknown);
        };
        if state.evicted.contains(&id) {
            return Upstream::Refused(CredentialDecision::Revoked);
        }
        // The agent just started, or lost its connection, and with it the word on every credential.
        if state.version.is_none() {
            return Upstream::Refused(CredentialDecision::Unavailable);
        }
        // Digests of random secrets: the time this comparison takes says nothing about a secret.
        match state.credentials.get(&id) {
            Some(held) if held.digest == credential.digest() => {}
            None if !state.unissued.contains_key(&id) => {
                return Upstream::Refused(CredentialDecision::Revoked);
            }
            None if placeholder(id) => {}
            _ => return Upstream::Refused(CredentialDecision::Unknown),
        }
        state
            .router
            .clone()
            .map_or(Upstream::Unrouted, Upstream::Direct)
    }

    /// Whether the node holds a router key and a router to use it with. Each change notifies.
    pub fn ready(&self) -> watch::Receiver<bool> {
        self.ready.subscribe()
    }
}

impl Upstreams for std::sync::Arc<Access> {
    fn upstream<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, Upstream> {
        Box::pin(std::future::ready(Access::upstream(
            self,
            credential,
            |_| false,
        )))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const HUB: Uuid = Uuid::from_u128(1);
    /// What a Hub at `437e9493` serialized: no `origin`, and `guarded` for a task Instance.
    const PREVIOUS_STATE: &str = include_str!("../testdata/437e9493/access-state.json");
    const PREVIOUS_ISSUED: &str = include_str!("../testdata/437e9493/access-issued.json");

    pub(crate) fn key(id: i64, letter: char) -> InstanceCredential {
        InstanceCredential::new(format!("instance-{id}.{}", letter.to_string().repeat(43)))
    }

    fn held(key: &InstanceCredential) -> HeldCredential {
        HeldCredential {
            digest: key.digest(),
            guarded: false,
        }
    }

    pub(crate) fn sealed(url: &str, key: &str) -> SealedRouter {
        SealedRouter {
            url: url.into(),
            sealed_key: format!("sealed:{key}"),
        }
    }

    pub(crate) fn open(sealed: &str) -> Option<String> {
        sealed.strip_prefix("sealed:").map(str::to_owned)
    }

    pub(crate) fn state(revision: u64, credentials: &[&InstanceCredential]) -> AccessState {
        let ids = credentials.iter().map(|key| key.instance_id().unwrap());
        AccessState {
            version: AccessVersion { hub: HUB, revision },
            origin: None,
            router: Some(sealed("https://router.test", "node-secret")),
            router_pending: false,
            credentials: ids
                .clone()
                .zip(credentials.iter().map(|key| held(key)))
                .collect(),
            unissued: BTreeMap::new(),
            instances: ids.collect(),
        }
    }

    fn update(revision: u64, change: AccessChange) -> AccessUpdate {
        AccessUpdate {
            version: AccessVersion { hub: HUB, revision },
            change,
        }
    }

    fn issued(key: &InstanceCredential) -> AccessChange {
        AccessChange::Issued {
            instance_id: key.instance_id().unwrap(),
            credential: held(key),
        }
    }

    fn ask(access: &Access, key: &InstanceCredential) -> Upstream {
        access.upstream(key, |_| false)
    }

    #[track_caller]
    fn admitted(access: &Access, key: &InstanceCredential) {
        let answer = ask(access, key);
        assert!(matches!(answer, Upstream::Direct(_)), "{answer:?}");
    }

    #[track_caller]
    fn refused(access: &Access, key: &InstanceCredential, decision: CredentialDecision) {
        assert_eq!(ask(access, key), Upstream::Refused(decision));
    }

    #[test]
    fn a_credential_is_admitted_only_while_the_node_holds_it() {
        use CredentialDecision::{Revoked, Unavailable, Unknown};
        let access = Access::default();
        let (first, second) = (key(7, 'A'), key(7, 'B'));
        refused(&access, &first, Unavailable);
        assert!(access.replace(state(5, &[&first]), &open));
        admitted(&access, &first);
        refused(&access, &second, Unknown);
        refused(&access, &key(8, 'A'), Revoked);
        refused(
            &access,
            &InstanceCredential::new("no credential".into()),
            Unknown,
        );

        // A rotation replaces the credential, and a revocation ends it.
        assert!(access.apply(update(6, issued(&second)), &open));
        refused(&access, &first, Unknown);
        admitted(&access, &second);
        let revoked = AccessChange::Revoked { instance_id: 7 };
        assert!(access.apply(update(7, revoked), &open));
        refused(&access, &second, Revoked);

        // An update from before the state changes nothing, and one from another Hub process asks for a new state.
        assert!(access.apply(update(6, issued(&second)), &open));
        refused(&access, &second, Revoked);
        let mut foreign = update(99, issued(&second));
        foreign.version.hub = Uuid::from_u128(2);
        assert!(!access.apply(foreign, &open));
        refused(&access, &second, Revoked);
        assert!(!access.apply(update(8, AccessChange::Resync), &open));
    }

    /// While the connection is away a rotation and a revocation pass unseen. Nothing the node held counts afterwards.
    #[test]
    fn a_reconnect_starts_from_the_hubs_complete_state() {
        let access = Access::default();
        let (rotated, revoked, kept) = (key(7, 'A'), key(8, 'A'), key(9, 'A'));
        access.replace(state(1, &[&rotated, &revoked, &kept]), &open);
        let mut ready = access.ready();
        assert!(*ready.borrow_and_update());
        access.forget();
        assert!(!*ready.borrow_and_update(), "no router key is loaded");
        for key in [&rotated, &revoked, &kept] {
            refused(&access, key, CredentialDecision::Unavailable);
        }
        // An update that arrives before the complete state belongs to nothing.
        assert!(!access.apply(update(2, issued(&revoked)), &open));

        let mut next = state(40, &[&key(7, 'B'), &kept]);
        next.router = Some(sealed("https://router.test", "rotated-secret"));
        assert!(access.replace(next, &open));
        assert!(*ready.borrow_and_update());
        refused(&access, &rotated, CredentialDecision::Unknown);
        refused(&access, &revoked, CredentialDecision::Revoked);
        let Upstream::Direct(router) = ask(&access, &kept) else {
            panic!("the kept credential is active");
        };
        assert_eq!(router.key.expose(), "rotated-secret");
    }

    /// Neither an update nor a whole state that the Hub sent before it knew of the destroy admits the Instance again.
    #[test]
    fn a_destroyed_instance_stays_refused_whatever_arrives_late() {
        use CredentialDecision::{Revoked, Unavailable};
        let access = Access::default();
        let (gone, sibling) = (key(7, 'A'), key(8, 'A'));
        access.evict(7);
        refused(&access, &gone, Revoked);
        refused(&access, &sibling, Unavailable);
        access.replace(state(1, &[&gone, &sibling]), &open);
        refused(&access, &gone, Revoked);
        assert!(access.apply(update(2, issued(&gone)), &open));
        refused(&access, &gone, Revoked);
        access.forget();
        refused(&access, &gone, Revoked);
        access.replace(state(3, &[&gone, &sibling]), &open);
        refused(&access, &gone, Revoked);
        admitted(&access, &sibling);
        // An Instance that moved back to this node is provisioned here again.
        access.readmit(7);
        admitted(&access, &gone);
    }

    /// Only the Hub's word that the Instance is gone ends the eviction, so the list never grows without end.
    #[test]
    fn an_eviction_lasts_until_the_hub_no_longer_records_the_instance() {
        let access = Access::default();
        let (failed, moved) = (key(7, 'A'), key(8, 'A'));
        access.replace(state(1, &[&failed, &moved]), &open);
        access.evict(7);
        access.evict(8);
        // 7 is being destroyed, 8 is gone from this node.
        let mut destroying = state(2, &[]);
        destroying.instances.insert(7);
        access.replace(destroying, &open);
        assert_eq!(access.state().evicted, [7].into());
        let revoked = AccessChange::Revoked { instance_id: 7 };
        assert!(access.apply(update(3, revoked), &open));
        assert_eq!(access.state().evicted, [7].into());
        access.replace(state(4, &[]), &open);
        assert!(access.state().evicted.is_empty());
        refused(&access, &failed, CredentialDecision::Revoked);
    }

    #[test]
    fn readiness_follows_the_loaded_router_key() {
        let access = Access::default();
        let ready = access.ready();
        let mut waiting = state(1, &[]);
        waiting.router = None;
        waiting.router_pending = true;
        assert!(
            !access.replace(waiting.clone(), &open),
            "the key is on its way"
        );
        assert!(!*ready.borrow());
        let router = |router| AccessChange::Router { router };
        let good = sealed("https://router.test", "node-secret");
        assert!(access.apply(update(2, router(good.clone())), &open));
        assert!(*ready.borrow());

        // A key this node cannot open, one that fits no header and a router without a usable URL are no router.
        let foreign = SealedRouter {
            sealed_key: "for another node".into(),
            ..good.clone()
        };
        let broken = sealed("https://router.test", "line\nbreak");
        let nowhere = sealed("router.test", "node-secret");
        for (revision, unusable) in [(3, foreign), (5, broken), (7, nowhere)] {
            assert!(!access.apply(update(revision, router(unusable.clone())), &open));
            assert!(!*ready.borrow(), "{unusable:?}");
            assert!(access.apply(update(revision + 1, router(good.clone())), &open));
            assert!(*ready.borrow());
            let mut unreadable = state(revision + 1, &[]);
            unreadable.router = Some(unusable);
            assert!(!access.replace(unreadable, &open));
            assert!(!*ready.borrow());
            access.replace(state(revision + 1, &[]), &open);
        }
        // The Hub takes the router away: the extension is off, or the node runs no Instances any more.
        waiting.router_pending = false;
        assert!(access.replace(waiting, &open));
        assert!(!*ready.borrow());
    }

    #[test]
    fn the_router_key_is_never_printed() {
        let access = Access::default();
        let key = key(7, 'A');
        access.replace(state(1, &[&key]), &open);
        let answer = ask(&access, &key);
        assert!(matches!(&answer, Upstream::Direct(router)
            if router.key.expose() == "node-secret" && router.url == "https://router.test"));
        assert!(!format!("{answer:?} {access:?}").contains("node-secret"));
    }

    /// A revoked credential is refused as such whether or not the node has its router key.
    #[test]
    fn a_node_without_a_router_key_admits_the_credential_and_names_no_router() {
        let access = Access::default();
        let mut waiting = state(1, &[&key(7, 'A')]);
        waiting.router = None;
        waiting.router_pending = true;
        assert!(!access.replace(waiting, &open));
        assert_eq!(ask(&access, &key(7, 'A')), Upstream::Unrouted);
        refused(&access, &key(7, 'B'), CredentialDecision::Unknown);
        refused(&access, &key(8, 'A'), CredentialDecision::Revoked);
    }

    /// The exact documents a Hub at `437e9493` sends, for a task Instance it tags as guarded. It names no origin.
    #[test]
    fn the_previous_hubs_state_and_issue_keep_direct_routing() {
        let access = Access::default();
        let state: AccessState = serde_json::from_str(PREVIOUS_STATE).unwrap();
        assert!(access.replace(state, &open), "nothing is missing");
        assert_eq!(access.origin(), None);
        admitted(&access, &key(7, 'A'));
        let issued: AccessUpdate = serde_json::from_str(PREVIOUS_ISSUED).unwrap();
        assert!(access.apply(issued, &open));
        refused(&access, &key(7, 'A'), CredentialDecision::Unknown);
        admitted(&access, &key(7, 'B'));
        // It also sends guard tags, which change nothing here.
        let tag = AccessChange::Tagged {
            instance_id: 7,
            guarded: true,
        };
        assert!(access.apply(update(3, tag), &open));
        admitted(&access, &key(7, 'B'));
    }

    /// Both are what an agent at `437e9493` decodes, where `guarded` has no default.
    #[test]
    fn a_credential_always_says_that_it_is_not_guarded() {
        let sent = serde_json::to_value(state(1, &[&key(7, 'A')])).unwrap();
        assert_eq!(sent["credentials"]["7"]["guarded"], false);
        let sent = serde_json::to_value(update(2, issued(&key(7, 'A')))).unwrap();
        assert_eq!(sent["change"]["credential"]["guarded"], false);
        // The next Hub drops it.
        let next: HeldCredential = serde_json::from_str(r#"{"digest":"d"}"#).unwrap();
        assert!(!next.guarded);
    }

    #[test]
    fn the_hubs_origin_comes_and_goes_with_its_state() {
        let access = Access::default();
        let mut named = state(1, &[]);
        named.origin = Some("10.44.0.1:8080".parse().unwrap());
        access.replace(named.clone(), &open);
        assert_eq!(access.origin(), named.origin);
        access.forget();
        assert_eq!(access.origin(), None);
    }

    #[test]
    fn a_placeholder_counts_only_until_its_instance_gets_a_credential() {
        let access = Access::default();
        let placeholder = key(7, 'A');
        let mut mac = state(1, &[]);
        mac.unissued.insert(7, true);
        access.replace(mac, &open);
        refused(&access, &placeholder, CredentialDecision::Unknown);
        let answer = access.upstream(&placeholder, |id| id == 7);
        assert!(matches!(answer, Upstream::Direct(_)));
        assert!(access.apply(update(2, issued(&key(7, 'B'))), &open));
        assert_eq!(
            access.upstream(&placeholder, |_| true),
            Upstream::Refused(CredentialDecision::Unknown)
        );
    }
}
