//! The Gateway's one in-process lock map. Every resource an admission or a running job holds is a [`Key`]: a
//! [`ResourceKind`] and the resource's name.
//!
//! A key has holders of two sorts:
//!
//! - A [`Claim`]: exclusive, all-or-nothing over its keys, held while its guard lives (a converge of a node, one send of
//!   a node's Routes, an import of a database, the capacity check, one idempotency key's admission). A claim fails, or
//!   waits, while any holder holds one of its keys.
//! - An Operation hold: a resource such as the Instance or database connection a running Operation works on. Recording the
//!   Operation registers it ([`crate::operations::record`]); a rollback of that transaction drops it; the Operation's
//!   end releases it ([`crate::db::finish_operation`]); after a Gateway restart, resume registers it again from the
//!   stored input. Admission asks whether a holder of certain kinds holds a key ([`Locks::held_by`]).
//!
//! A waiter waits on the map itself: every release wakes every waiter, which checks again ([`Locks::claim`],
//! [`Locks::wait_free`]). It never sleeps on a timer.
//!
//! The map lives only in memory, so it never outlives the process that took it. It is never awaited inside a database
//! transaction: inside one, only the non-blocking [`Locks::try_claim`] and [`Locks::held_by`] run, and every wait
//! runs before the transaction opens ([`crate::db::transaction`] marks the open transaction, and a wait in it panics).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use uuid::Uuid;

/// What a key names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ResourceKind {
    /// A node a converge, a role change, node add or remove, or a Tool change works on.
    Node,
    /// One Cluster's membership, settings or activation state (named by id).
    Cluster,
    /// A Route a running Operation publishes, changes or withdraws (`409 operation.target_busy`).
    Route,
    /// A node's Route sends: one converge at a time computes its sites and sends them, so the node applies them in the
    /// order the Gateway computed them. Held only while one send runs; a sender waits for it, never refused.
    RouteSend,
    /// A full VPN snapshot and its delivery to the hub.
    VpnSend,
    /// Downloads and validates one agent release into the bootstrap cache.
    BootstrapAgent,
    /// A connection being attached to an Instance or destroyed (named by slug).
    DatabaseConnection,
    /// A managed database server an Operation changes (`409 operation.target_busy`).
    DatabaseServer,
    /// A database an import fills: its id and when it was made, so a record made again under the same id is another.
    DatabaseImport,
    /// An Instance a running Operation holds (`409 operation.target_busy`, `process.operation_busy`).
    Instance,
    /// A Project default's seed (named by the default's id), which each running `instance.create` of a copy holds so no
    /// deploy swaps the seed under it. Copies share it; a default deploy waits for it (`409 operation.target_busy`).
    Seed,
    /// A Schedule whose timer or service an Operation is changing.
    Schedule,
    /// A node service Process a running Operation changes or attaches.
    Process,
    /// The production capacity check and reservation: one at a time, so two deploys never count the same free memory.
    Capacity,
    /// One caller's idempotency key while its request is admitted.
    IdempotencyKey,
    /// A node's access edges through their transaction and any post-commit revoke.
    NodeAccess,
    /// Orders realtime auth replies ahead of the connection scan that revokes them.
    RealtimeAdmission,
    /// A websocket registry mutation and its KV publication.
    WebsocketRegistry,
    /// An app's attachment, rotation or removal.
    WebsocketApp,
    /// Mutations of the singleton GitHub App webhook binding.
    GitHubWebhook,
    /// One in-flight handler for a signed GitHub delivery GUID.
    GitHubDelivery,
    /// Serializes OAuth user-token refreshes per profile so single-use refresh tokens never race.
    GitHubUserRefresh,
    /// Exclusive Max-1 guard for bounded CI Scale Set proofs (global and per-node).
    CiScaleSet,
    /// One in-flight macOS release signing run on the signing host.
    MacosSigning,
    /// A claim scoped to an extension-owned resource.
    Extension(&'static str),
}

/// One lockable resource.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key(pub ResourceKind, pub String);

impl Key {
    pub fn new(kind: ResourceKind, name: impl Into<String>) -> Self {
        Self(kind, name.into())
    }

    /// The resource's name, as a busy answer reports it.
    pub fn name(&self) -> &str {
        &self.1
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Holder {
    Claim(u64),
    Operation { id: Uuid, kind: String },
}

struct Inner {
    held: Mutex<HashMap<Key, Vec<Holder>>>,
    /// Counts releases; a waiter watches it.
    released: watch::Sender<u64>,
    next_claim: AtomicU64,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            held: Mutex::default(),
            released: watch::Sender::new(0),
            next_claim: AtomicU64::new(0),
        }
    }
}

/// The lock map. Clones share it.
#[derive(Clone, Default)]
pub struct Locks(Arc<Inner>);

tokio::task_local! {
    /// Set while the task runs a database transaction ([`crate::db::transaction`]).
    pub static IN_TRANSACTION: ();
}

/// Whether the current task runs a database transaction.
pub fn in_transaction() -> bool {
    IN_TRANSACTION.try_with(|()| ()).is_ok()
}

impl Locks {
    /// The access key shared by identity changes, grant changes and credential issuance.
    pub fn node_access_key(node: &str) -> Key {
        Key::new(ResourceKind::NodeAccess, node)
    }

    /// Keeps grant changes and their revokes on either side of an identity change.
    pub async fn claim_node_access<'a>(&self, nodes: impl IntoIterator<Item = &'a str>) -> Claim {
        self.claim(nodes.into_iter().map(Self::node_access_key), None)
            .await
            .expect("an untimed node access claim waits until free")
    }

    /// Bounds admission time so an HTTP route retains its remaining budget for revocation.
    pub async fn claim_revoking<'a>(
        &self,
        nodes: impl IntoIterator<Item = &'a str>,
    ) -> crate::api::ApiResult<Claim> {
        self.claim(
            nodes.into_iter().map(Self::node_access_key),
            Some(Duration::from_secs(10)),
        )
        .await
        .map_err(|node| {
            crate::api::ApiError::conflict(
                "node.busy",
                format!(
                    "An access change is already running on node {}.",
                    node.name()
                ),
            )
        })
    }

    /// Holds every key in `keys`, or none: the first held key (in sorted order) is the error.
    pub fn try_claim(&self, keys: impl IntoIterator<Item = Key>) -> Result<Claim, Key> {
        let mut keys: Vec<Key> = keys.into_iter().collect();
        keys.sort();
        keys.dedup();
        let mut held = self.0.held.lock().expect("locks");
        if let Some(busy) = keys
            .iter()
            .find(|k| held.get(*k).is_some_and(|h| !h.is_empty()))
        {
            return Err(busy.clone());
        }
        let id = self.0.next_claim.fetch_add(1, Ordering::Relaxed);
        for k in &keys {
            held.entry(k.clone()).or_default().push(Holder::Claim(id));
        }
        Ok(Claim {
            locks: self.clone(),
            id,
            keys,
        })
    }

    /// [`Locks::try_claim`] of `names`, each of `kind`.
    pub fn try_claim_all(&self, kind: ResourceKind, names: &[String]) -> Result<Claim, String> {
        self.try_claim(names.iter().map(|n| Key::new(kind, n.as_str())))
            .map_err(|busy| busy.1)
    }

    /// Holds every key in `keys`, waiting while any is held, up to `wait` (forever when `None`). The error is a key
    /// still held when the wait ended. Never call it inside a database transaction.
    pub async fn claim(
        &self,
        keys: impl IntoIterator<Item = Key>,
        wait: Option<Duration>,
    ) -> Result<Claim, Key> {
        let keys: Vec<Key> = keys.into_iter().collect();
        self.wait_until(wait, || self.try_claim(keys.iter().cloned()))
            .await
    }

    /// Whether any holder holds `key`.
    pub fn held(&self, key: &Key) -> bool {
        self.0
            .held
            .lock()
            .expect("locks")
            .get(key)
            .is_some_and(|h| !h.is_empty())
    }

    /// Whether a running Operation other than `except` holds `key`.
    pub fn held_by_other(&self, key: &Key, except: Option<Uuid>) -> bool {
        self.0
            .held
            .lock()
            .expect("locks")
            .get(key)
            .is_some_and(|holders| {
                holders
                    .iter()
                    .any(|h| matches!(h, Holder::Operation { id, .. } if Some(*id) != except))
            })
    }

    /// Whether a running Operation of one of `kinds` holds `key`.
    pub fn held_by(&self, key: &Key, kinds: &[&str]) -> bool {
        self.operation_holding(key, kinds, None).is_some()
    }

    /// An Operation holding the key, excluding a holder the caller is about to supersede.
    pub fn operation_holding(
        &self,
        key: &Key,
        kinds: &[&str],
        except: Option<Uuid>,
    ) -> Option<Uuid> {
        self.0
            .held
            .lock()
            .expect("locks")
            .get(key)?
            .iter()
            .find_map(|holder| match holder {
                Holder::Operation { id, kind }
                    if Some(*id) != except && kinds.contains(&kind.as_str()) =>
                {
                    Some(*id)
                }
                _ => None,
            })
    }

    /// Waits until no running Operation of `kinds` holds `key`, up to `wait`. Answers whether it came free. Never call
    /// it inside a database transaction.
    pub async fn wait_free(&self, key: &Key, kinds: &[&str], wait: Duration) -> bool {
        self.wait_until(Some(wait), || {
            if self.held_by(key, kinds) {
                Err(())
            } else {
                Ok(())
            }
        })
        .await
        .is_ok()
    }

    /// Waits until `attempt` succeeds, trying again on each release (a claim dropped, an Operation ended), up to
    /// `wait` (forever when `None`); the last error when it ran out. For a condition only a release can change.
    pub async fn wait_until<T, E>(
        &self,
        wait: Option<Duration>,
        mut attempt: impl FnMut() -> Result<T, E>,
    ) -> Result<T, E> {
        let mut releases = self.releases(wait);
        loop {
            match attempt() {
                Ok(done) => return Ok(done),
                Err(busy) => {
                    if !releases.next().await {
                        return Err(busy);
                    }
                }
            }
        }
    }

    /// The releases from now on, for a wait whose check is async ([`Releases::next`] after each failed check), up to
    /// `wait` (forever when `None`). Never call it inside a database transaction.
    pub fn releases(&self, wait: Option<Duration>) -> Releases {
        assert!(
            !in_transaction(),
            "a lock wait inside a database transaction would hold the only connection"
        );
        Releases {
            rx: self.0.released.subscribe(),
            deadline: wait.map(|w| tokio::time::Instant::now() + w),
        }
    }

    /// Registers the holds of running Operation `id` of `kind` on `keys`. Registering again adds nothing.
    pub fn hold(&self, id: Uuid, kind: &str, keys: &[Key]) {
        let mut held = self.0.held.lock().expect("locks");
        for k in keys {
            let holders = held.entry(k.clone()).or_default();
            if !holders
                .iter()
                .any(|h| matches!(h, Holder::Operation { id: o, .. } if *o == id))
            {
                holders.push(Holder::Operation {
                    id,
                    kind: kind.to_owned(),
                });
            }
        }
    }

    /// Drops every hold of Operation `id` and wakes the waiters.
    pub fn release(&self, id: Uuid) {
        self.remove(|h| matches!(h, Holder::Operation { id: o, .. } if *o == id));
    }

    /// Wakes every waiter to check again: something a wait also reads (such as a running Operation's record) changed.
    pub fn changed(&self) {
        self.0.released.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn remove(&self, gone: impl Fn(&Holder) -> bool) {
        {
            let mut held = self.0.held.lock().expect("locks");
            held.retain(|_, holders| {
                holders.retain(|h| !gone(h));
                !holders.is_empty()
            });
        }
        self.changed();
    }
}

/// A waiter's view of the releases. It starts at the subscription, so a release between a failed check and
/// [`Releases::next`] is never missed.
pub struct Releases {
    rx: watch::Receiver<u64>,
    deadline: Option<tokio::time::Instant>,
}

impl Releases {
    /// Waits for the next release; false once the wait's deadline passed first.
    pub async fn next(&mut self) -> bool {
        let changed = self.rx.changed();
        let ok = match self.deadline {
            None => changed.await.is_ok(),
            Some(deadline) => {
                matches!(tokio::time::timeout_at(deadline, changed).await, Ok(Ok(())))
            }
        };
        self.rx.mark_unchanged();
        ok
    }
}

/// Held keys; dropping it frees them and wakes the waiters.
pub struct Claim {
    locks: Locks,
    id: u64,
    keys: Vec<Key>,
}

impl Claim {
    /// The keys it holds, sorted.
    pub fn keys(&self) -> &[Key] {
        &self.keys
    }
}

impl std::fmt::Debug for Claim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Claim").field("keys", &self.keys).finish()
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let id = self.id;
        self.locks
            .remove(|h| matches!(h, Holder::Claim(c) if *c == id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(n: &str) -> Key {
        Key::new(ResourceKind::Node, n)
    }

    #[test]
    fn claims_are_all_or_nothing_and_free_on_drop() {
        let locks = Locks::default();
        let a = locks.try_claim([node("a"), node("b")]).unwrap();
        assert_eq!(
            locks.try_claim([node("c"), node("b")]).unwrap_err(),
            node("b")
        );
        // The failed claim took nothing.
        let c = locks.try_claim([node("c")]).unwrap();
        drop(a);
        assert!(!locks.held(&node("a")));
        locks.try_claim([node("a"), node("b")]).unwrap();
        drop(c);
    }

    #[test]
    fn kinds_are_separate_namespaces() {
        let locks = Locks::default();
        let _node = locks.try_claim([node("n1")]).unwrap();
        locks
            .try_claim([Key::new(ResourceKind::RouteSend, "n1")])
            .unwrap();
    }

    #[tokio::test]
    async fn a_waiter_wakes_when_the_lock_is_released() {
        let locks = Locks::default();
        let held = locks.try_claim([node("n1")]).unwrap();
        let waiter = {
            let locks = locks.clone();
            tokio::spawn(async move {
                locks
                    .claim([node("n1")], Some(Duration::from_secs(30)))
                    .await
                    .map(|c| c.keys().to_vec())
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(held);
        let got = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the waiter woke on release")
            .unwrap();
        assert_eq!(got.unwrap(), vec![node("n1")]);
    }

    #[tokio::test]
    async fn a_wait_ends_with_the_held_key_at_its_deadline() {
        let locks = Locks::default();
        let _held = locks.try_claim([node("n1")]).unwrap();
        tokio::time::pause();
        let res = locks
            .claim([node("n1")], Some(Duration::from_millis(50)))
            .await;
        assert_eq!(res.unwrap_err(), node("n1"));
    }

    /// Concurrent admissions of one key run one at a time: each holds it alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_admissions_serialize() {
        let locks = Locks::default();
        let inside = Arc::new(AtomicU64::new(0));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let (locks, inside) = (locks.clone(), Arc::clone(&inside));
            tasks.push(tokio::spawn(async move {
                let _claim = locks.claim([node("n1")], None).await.unwrap();
                assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0, "two held the key");
                tokio::task::yield_now().await;
                inside.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
    }

    /// Claims of overlapping key sets, given in opposite orders, never deadlock: each takes all its keys at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn overlapping_multi_key_claims_do_not_deadlock() {
        let locks = Locks::default();
        let mut tasks = Vec::new();
        for i in 0..32 {
            let locks = locks.clone();
            let keys = if i % 2 == 0 {
                vec![node("a"), node("b")]
            } else {
                vec![node("b"), node("a")]
            };
            tasks.push(tokio::spawn(async move {
                let claim = locks.claim(keys, None).await.unwrap();
                assert_eq!(claim.keys(), [node("a"), node("b")]);
                tokio::task::yield_now().await;
            }));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            for t in tasks {
                t.await.unwrap();
            }
        })
        .await
        .expect("no deadlock");
    }

    #[tokio::test]
    async fn operation_holds_answer_by_kind_and_wake_waiters_on_release() {
        let locks = Locks::default();
        let op = Uuid::new_v4();
        let instance = Key::new(ResourceKind::Instance, "7");
        locks.hold(op, "instance.deploy", std::slice::from_ref(&instance));
        locks.hold(op, "instance.deploy", std::slice::from_ref(&instance));
        assert!(locks.held_by(&instance, &["instance.deploy"]));
        assert!(!locks.held_by(&instance, &["process.start"]));
        // An exclusive claim waits for the Operation too.
        assert!(locks.try_claim([instance.clone()]).is_err());
        let waiter = {
            let (locks, instance) = (locks.clone(), instance.clone());
            tokio::spawn(async move {
                locks
                    .wait_free(&instance, &["instance.deploy"], Duration::from_secs(30))
                    .await
            })
        };
        tokio::task::yield_now().await;
        locks.release(op);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap()
        );
        assert!(!locks.held(&instance));
    }

    #[tokio::test]
    #[should_panic(expected = "inside a database transaction")]
    async fn a_wait_inside_a_transaction_is_refused() {
        let locks = Locks::default();
        IN_TRANSACTION
            .scope((), async {
                let _ = locks.claim([node("n1")], None).await;
            })
            .await;
    }
}
