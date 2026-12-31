//! The Hub's one in-process lock map. Every resource an admission or a running job holds is a [`Key`]: a
//! [`ResourceKind`] and the resource's name, or a node's identity.
//!
//! A key has holders of two sorts:
//!
//! - A [`Claim`]: exclusive, all-or-nothing over its keys, held while its guard lives (a converge of a node, one send of
//!   a node's Routes, an import of a database, the capacity check, one idempotency key's admission). A claim fails, or
//!   waits, while any holder holds one of its keys.
//! - An Operation hold: a resource such as the Instance or database connection a running Operation works on. Recording the
//!   Operation registers it ([`crate::operations::record`]); a rollback of that transaction drops it; the Operation's
//!   end releases it ([`crate::db::finish_operation`]); after a Hub restart, resume registers it again from the
//!   stored input. Admission asks whether a holder of certain kinds holds a key ([`Locks::held_by`]).
//!
//! Beside the keys, the map orders the firewall paths to a node and the switches of that node to strict access: see [`paths`].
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

use crate::node_id::NodeId;

pub mod paths;

/// Ownership mode for a resource in the Hub's FIFO lock map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Compatible readers at the front of each resource's queue may hold the resource concurrently.
    Shared,
    /// Exclusive ownership: executes alone on the resource, never concurrently with readers or other writers.
    Exclusive,
}

/// What a key names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ResourceKind {
    /// A node a converge, a role change, node add or remove, or a Tool change works on. The lock is the node's own: a node
    /// that takes its name or address later has another one. See [`Key::node`].
    Node(NodeId),
    /// One Cluster's membership, settings or activation state (named by id).
    Cluster,
    /// A Route a running Operation publishes, changes or withdraws (`409 operation.target_busy`).
    Route,
    /// A node's Route sends: one converge at a time computes its sites and sends them, so the node applies them in the
    /// order the Hub computed them. Held only while one send runs; a sender waits for it, never refused.
    RouteSend,
    /// A full VPN snapshot and its delivery to the hub.
    VpnSend,
    /// A node's firewall snapshot, from its building until the order that carried it is settled
    /// ([`crate::firewall::snapshot`]). A sender waits for it, never refused.
    FirewallSend,
    /// A node's Remote Control Terminal order, from reading what it should hold until its receipt is recorded. A sender
    /// waits for it, never refused.
    TerminalSend,
    /// The one background check of a node's Terminal order that waits for [`Self::TerminalSend`].
    TerminalCheck,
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
    /// The run of a `workflow` Project schedule, while its Instance is being made or destroyed.
    ScheduleRun,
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

    /// The lock of node `id`.
    pub fn node(id: NodeId) -> Self {
        Self(ResourceKind::Node(id), id.to_string())
    }

    /// The resource's name, as a busy answer reports it.
    pub fn name(&self) -> &str {
        &self.1
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Holder {
    Claim {
        id: u64,
        /// The Operation that keeps it until it ends.
        operation: Option<Uuid>,
        /// Whoever took it.
        by: Option<paths::Party>,
    },
    Operation {
        id: Uuid,
        kind: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QueueEntry {
    seq: u64,
    id: Uuid,
    kind: String,
    mode: Mode,
}

#[derive(Clone, Debug)]
struct QueuedOp {
    seq: u64,
    mode: Mode,
    keys: Vec<Key>,
    granted: bool,
}

#[derive(Default)]
struct LockState {
    held: HashMap<Key, Vec<Holder>>,
    queues: HashMap<Key, Vec<QueueEntry>>,
    queued_ops: HashMap<Uuid, QueuedOp>,
    next_seq: u64,
    paths: paths::Order,
}

struct Inner {
    state: Mutex<LockState>,
    /// Counts releases; a waiter watches it.
    released: watch::Sender<u64>,
    next_claim: AtomicU64,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            released: watch::Sender::new(0),
            next_claim: AtomicU64::new(0),
        }
    }
}

fn key_eligible(state: &LockState, key: &Key, id: Uuid, seq: u64, mode: Mode) -> bool {
    if state.held.get(key).is_some_and(|holders| {
        holders.iter().any(|h| match h {
            Holder::Claim { operation, .. } => *operation != Some(id),
            Holder::Operation { id: other, .. } => *other != id,
        })
    }) {
        return false;
    }
    let Some(queue) = state.queues.get(key) else {
        return true;
    };
    match mode {
        Mode::Exclusive => {
            queue.first().is_some_and(|first| first.id == id)
                && !queue.iter().any(|entry| {
                    entry.id != id && state.queued_ops.get(&entry.id).is_some_and(|op| op.granted)
                })
        }
        Mode::Shared => !queue.iter().any(|entry| {
            entry.id != id
                && entry.mode == Mode::Exclusive
                && (entry.seq < seq || state.queued_ops.get(&entry.id).is_some_and(|op| op.granted))
        }),
    }
}

fn promote_waiters(state: &mut LockState) {
    let mut pending: Vec<(u64, Uuid)> = state
        .queued_ops
        .iter()
        .filter_map(|(&id, op)| (!op.granted).then_some((op.seq, id)))
        .collect();
    pending.sort_unstable();
    for (_, id) in pending {
        let eligible = {
            let Some(op) = state.queued_ops.get(&id) else {
                continue;
            };
            op.keys
                .iter()
                .all(|key| key_eligible(state, key, id, op.seq, op.mode))
        };
        if eligible && let Some(op) = state.queued_ops.get_mut(&id) {
            op.granted = true;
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
        let by = paths::Party::current();
        let mut state = self.0.state.lock().expect("locks");
        if let Some(busy) = keys.iter().find(|k| {
            state.held.get(*k).is_some_and(|h| !h.is_empty())
                || state.queues.get(*k).is_some_and(|q| !q.is_empty())
        }) {
            return Err(busy.clone());
        }
        let id = self.0.next_claim.fetch_add(1, Ordering::Relaxed);
        for k in &keys {
            state
                .held
                .entry(k.clone())
                .or_default()
                .push(Holder::Claim {
                    id,
                    operation: None,
                    by,
                });
        }
        Ok(Claim {
            locks: self.clone(),
            id,
            keys,
            attached: false,
        })
    }

    /// [`Locks::try_claim`] of every node in `nodes`.
    pub fn try_claim_nodes(&self, nodes: impl IntoIterator<Item = NodeId>) -> Result<Claim, Key> {
        self.try_claim(nodes.into_iter().map(Key::node))
    }

    /// Holds every key in `keys`, waiting while any is held, up to `wait` (forever when `None`). The error is a key
    /// still held when the wait ended. Never call it inside a database transaction.
    pub async fn claim(
        &self,
        keys: impl IntoIterator<Item = Key>,
        wait: Option<Duration>,
    ) -> Result<Claim, Key> {
        let keys: Vec<Key> = keys.into_iter().collect();
        assert!(
            !in_transaction(),
            "a lock wait inside a database transaction would hold the only connection"
        );
        if let Ok(claim) = self.try_claim(keys.iter().cloned()) {
            return Ok(claim);
        }
        // Whoever holds one of them, and waits for a switch behind this one, goes on ([`paths`]).
        let _waiting = self.waiting(paths::Party::current(), paths::On::Keys(keys.clone()));
        self.wait_until(wait, || self.try_claim(keys.iter().cloned()))
            .await
    }

    /// Whether any holder or FIFO waiter holds `key`.
    pub fn held(&self, key: &Key) -> bool {
        let state = self.0.state.lock().expect("locks");
        state.held.get(key).is_some_and(|h| !h.is_empty())
            || state.queues.get(key).is_some_and(|q| !q.is_empty())
    }

    /// Whether a synchronous in-memory [`Claim`] currently holds `key`.
    pub fn has_claim(&self, key: &Key) -> bool {
        self.0
            .state
            .lock()
            .expect("locks")
            .held
            .get(key)
            .is_some_and(|holders| holders.iter().any(|h| matches!(h, Holder::Claim { .. })))
    }

    /// Whether a synchronous in-memory [`Claim`] currently holds `node`.
    pub fn has_node_claim(&self, node: NodeId) -> bool {
        self.has_claim(&Key::node(node))
    }

    /// Whether an exclusive [`Claim`] or exclusive FIFO Operation (other than `except`) owns or waits on `key`.
    pub fn has_exclusive(&self, key: &Key, except: Option<Uuid>) -> bool {
        let state = self.0.state.lock().expect("locks");
        let claim_held = state.held.get(key).is_some_and(|holders| {
            holders.iter().any(|h| {
                matches!(
                    h,
                    Holder::Claim { operation, .. } if except.is_none() || *operation != except
                )
            })
        });
        if claim_held {
            return true;
        }
        state.queues.get(key).is_some_and(|queue| {
            queue
                .iter()
                .any(|entry| entry.mode == Mode::Exclusive && Some(entry.id) != except)
        })
    }

    /// Whether an exclusive [`Claim`] or exclusive FIFO Operation (other than `except`) owns or waits on `node`.
    pub fn has_exclusive_node(&self, node: NodeId, except: Option<Uuid>) -> bool {
        self.has_exclusive(&Key::node(node), except)
    }

    /// Whether a running Operation other than `except` holds or waits on `key`.
    pub fn held_by_other(&self, key: &Key, except: Option<Uuid>) -> bool {
        let state = self.0.state.lock().expect("locks");
        state.held.get(key).is_some_and(|holders| {
            holders.iter().any(|h| match h {
                Holder::Operation { id, .. }
                | Holder::Claim {
                    operation: Some(id),
                    ..
                } => Some(*id) != except,
                Holder::Claim {
                    operation: None, ..
                } => false,
            })
        }) || state
            .queues
            .get(key)
            .is_some_and(|queue| queue.iter().any(|entry| Some(entry.id) != except))
    }

    /// Whether Operation `id` currently holds any resource, attached claim, or FIFO queue entry.
    pub fn has_operation(&self, id: Uuid) -> bool {
        let state = self.0.state.lock().expect("locks");
        state.queued_ops.contains_key(&id)
            || state.held.values().any(|holders| {
                holders.iter().any(|h| {
                    matches!(
                        h,
                        Holder::Operation { id: o, .. }
                            | Holder::Claim {
                                operation: Some(o),
                                ..
                            }
                            if *o == id
                    )
                })
            })
    }

    /// Attaches `claim` to Operation `op_id` so [`Locks::release`] (called in
    /// `db::finish_operation`'s `after_commit` hook and `OperationLockGuard::drop`) frees it
    /// atomically when the Operation publishes its terminal status.
    pub fn attach_claim_to_operation(&self, op_id: Uuid, mut claim: Claim) {
        {
            let mut state = self.0.state.lock().expect("locks");
            for key in &claim.keys {
                if let Some(holders) = state.held.get_mut(key) {
                    for holder in holders.iter_mut() {
                        if let Holder::Claim { id, operation, .. } = holder
                            && *id == claim.id
                        {
                            *operation = Some(op_id);
                        }
                    }
                }
            }
            promote_waiters(&mut state);
        }
        claim.attached = true;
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
        let state = self.0.state.lock().expect("locks");
        if let Some(id) = state.held.get(key).and_then(|holders| {
            holders.iter().find_map(|holder| match holder {
                Holder::Operation { id, kind }
                    if Some(*id) != except && kinds.contains(&kind.as_str()) =>
                {
                    Some(*id)
                }
                _ => None,
            })
        }) {
            return Some(id);
        }
        state.queues.get(key)?.iter().find_map(|entry| {
            (Some(entry.id) != except && kinds.contains(&entry.kind.as_str())).then_some(entry.id)
        })
    }

    /// Whether Operation `id` currently has a FIFO entry in the lock map.
    pub fn has_queued_operation(&self, id: Uuid) -> bool {
        self.0
            .state
            .lock()
            .expect("locks")
            .queued_ops
            .contains_key(&id)
    }

    /// Whether Operation `id` has been granted all its FIFO keys (or holds none).
    pub fn operation_granted(&self, id: Uuid) -> bool {
        self.0
            .state
            .lock()
            .expect("locks")
            .queued_ops
            .get(&id)
            .is_none_or(|op| op.granted)
    }

    /// Registers an Operation's per-resource holds (`resource_keys`) and FIFO node ownership (`fifo_keys`, `mode`)
    /// atomically under the lock map mutex, ordered by `seq` (SQLite `operations.rowid` when persisted).
    ///
    /// Returns `true` when every key in `fifo_keys` is immediately granted (or `fifo_keys` is empty), and
    /// `false` when the Operation is queued waiting for earlier holders/waiters to finish.
    pub fn enqueue_operation(
        &self,
        id: Uuid,
        kind: &str,
        seq: Option<u64>,
        mode: Mode,
        fifo_keys: &[Key],
        resource_keys: &[Key],
    ) -> bool {
        let mut fifo_keys = fifo_keys.to_vec();
        fifo_keys.sort();
        fifo_keys.dedup();
        let mut state = self.0.state.lock().expect("locks");
        for k in resource_keys {
            let holders = state.held.entry(k.clone()).or_default();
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
        if fifo_keys.is_empty() {
            return true;
        }
        if let Some(existing) = state.queued_ops.get(&id) {
            return existing.granted;
        }
        let entry_seq = match seq {
            Some(seq) => {
                state.next_seq = state.next_seq.max(seq);
                seq
            }
            None => {
                state.next_seq = state.next_seq.saturating_add(1);
                state.next_seq
            }
        };
        let entry = QueueEntry {
            seq: entry_seq,
            id,
            kind: kind.to_owned(),
            mode,
        };
        for k in &fifo_keys {
            let queue = state.queues.entry(k.clone()).or_default();
            let pos = queue
                .iter()
                .position(|existing| existing.seq > entry_seq)
                .unwrap_or(queue.len());
            queue.insert(pos, entry.clone());
        }
        state.queued_ops.insert(
            id,
            QueuedOp {
                seq: entry_seq,
                mode,
                keys: fifo_keys,
                granted: false,
            },
        );
        promote_waiters(&mut state);
        state.queued_ops.get(&id).is_some_and(|op| op.granted)
    }

    /// Waits without polling until Operation `id` is granted all of its FIFO keys. Never call inside a transaction.
    pub async fn acquire_operation(&self, id: Uuid) {
        assert!(
            !in_transaction(),
            "a lock wait inside a database transaction would hold the only connection"
        );
        let mut releases = self.releases(None);
        loop {
            if self.operation_granted(id) {
                return;
            }
            if !releases.next().await {
                return;
            }
        }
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
        let mut state = self.0.state.lock().expect("locks");
        for k in keys {
            let holders = state.held.entry(k.clone()).or_default();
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

    /// Drops every hold, attached claim, and FIFO queue entry of Operation `id`, promotes newly
    /// eligible waiters, and wakes waiters.
    pub fn release(&self, id: Uuid) {
        {
            let mut state = self.0.state.lock().expect("locks");
            state.held.retain(|_, holders| {
                holders.retain(|h| {
                    !matches!(
                        h,
                        Holder::Operation { id: o, .. }
                            | Holder::Claim {
                                operation: Some(o),
                                ..
                            }
                            if *o == id
                    )
                });
                !holders.is_empty()
            });
            if let Some(op) = state.queued_ops.remove(&id) {
                for key in &op.keys {
                    if let Some(queue) = state.queues.get_mut(key) {
                        queue.retain(|entry| entry.id != id);
                        if queue.is_empty() {
                            state.queues.remove(key);
                        }
                    }
                }
            }
            state.paths.release(id);
            promote_waiters(&mut state);
        }
        self.changed();
    }

    /// Wakes every waiter to check again: something a wait also reads (such as a running Operation's record) changed.
    pub fn changed(&self) {
        self.0.released.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn release_claim(&self, claim_id: u64) {
        {
            let mut state = self.0.state.lock().expect("locks");
            state.held.retain(|_, holders| {
                holders.retain(|h| !matches!(h, Holder::Claim { id, .. } if *id == claim_id));
                !holders.is_empty()
            });
            promote_waiters(&mut state);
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

/// Held keys; dropping it frees them and wakes the waiters unless attached to an Operation.
pub struct Claim {
    locks: Locks,
    id: u64,
    keys: Vec<Key>,
    attached: bool,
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
        if !self.attached {
            self.locks.release_claim(self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity the test's node `n` has: the same one for the same name.
    fn id(n: &str) -> NodeId {
        let digits = n
            .bytes()
            .fold(0_u64, |sum, byte| sum * 251 + u64::from(byte));
        format!("00000000-0000-4000-8000-{:012x}", digits % (1 << 48))
            .parse()
            .unwrap()
    }

    fn node(n: &str) -> Key {
        Key::node(id(n))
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
    fn attached_claim_stays_held_across_drop_and_releases_with_operation() {
        let locks = Locks::default();
        let key = Key::new(ResourceKind::Extension("tasks"), "task-42");
        let op_id = Uuid::new_v4();
        let claim = locks.try_claim([key.clone()]).unwrap();
        locks.attach_claim_to_operation(op_id, claim);
        // Dropping the transferred Claim must not release the key early.
        assert!(locks.held(&key));
        assert!(locks.has_claim(&key));
        assert!(locks.has_operation(op_id));
        assert!(locks.try_claim([key.clone()]).is_err());

        // Releasing the Operation atomically frees the attached Claim.
        locks.release(op_id);
        assert!(!locks.held(&key));
        assert!(!locks.has_claim(&key));
        assert!(!locks.has_operation(op_id));
        let next = locks.try_claim([key]).unwrap();
        drop(next);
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

    #[test]
    fn fifo_shared_readers_run_together_writer_waits_and_blocks_later_readers() {
        let locks = Locks::default();
        let r1 = Uuid::new_v4();
        let r2 = Uuid::new_v4();
        let w1 = Uuid::new_v4();
        let r3 = Uuid::new_v4();
        let r4 = Uuid::new_v4();
        let n = [node("beast")];

        // Two compatible readers at front together.
        assert!(locks.enqueue_operation(r1, "instance.deploy", Some(1), Mode::Shared, &n, &[]));
        assert!(locks.enqueue_operation(r2, "instance.create", Some(2), Mode::Shared, &n, &[]));
        assert!(locks.operation_granted(r1));
        assert!(locks.operation_granted(r2));
        assert!(!locks.has_exclusive_node(id("beast"), None));

        // Two distinct exclusive writers queue in FIFO order behind R1 and R2.
        assert!(!locks.enqueue_operation(w1, "node.converge", Some(3), Mode::Exclusive, &n, &[]));
        assert!(!locks.operation_granted(w1));
        assert!(locks.has_exclusive_node(id("beast"), None));
        let w2 = Uuid::new_v4();
        assert!(!locks.enqueue_operation(w2, "tool.update", Some(4), Mode::Exclusive, &n, &[]));
        assert!(!locks.operation_granted(w2));

        // Later readers MUST NOT overtake waiting exclusives W1 and W2.
        assert!(!locks.enqueue_operation(r3, "instance.deploy", Some(5), Mode::Shared, &n, &[]));
        assert!(!locks.enqueue_operation(r4, "instance.create", Some(6), Mode::Shared, &n, &[]));

        // Releasing R1 alone does not grant W1 while R2 still runs.
        locks.release(r1);
        assert!(!locks.operation_granted(w1));
        assert!(!locks.operation_granted(w2));
        assert!(!locks.operation_granted(r3));

        // Releasing R2 grants W1 alone; W2, R3 and R4 remain blocked behind W1.
        locks.release(r2);
        assert!(locks.operation_granted(w1));
        assert!(!locks.operation_granted(w2));
        assert!(!locks.operation_granted(r3));
        assert!(!locks.operation_granted(r4));

        // Releasing W1 grants W2 alone; R3 and R4 remain blocked behind W2.
        locks.release(w1);
        assert!(locks.operation_granted(w2));
        assert!(!locks.operation_granted(r3));
        assert!(!locks.operation_granted(r4));

        // Releasing W2 grants compatible readers R3 and R4 together!
        locks.release(w2);
        assert!(locks.operation_granted(r3));
        assert!(locks.operation_granted(r4));
        locks.release(r3);
        locks.release(r4);
        assert!(!locks.held(&node("beast")));
    }

    #[test]
    fn fifo_multi_target_all_or_none_retains_place_and_unrelated_nodes_proceed() {
        let locks = Locks::default();
        let r_a = Uuid::new_v4();
        let w_ab = Uuid::new_v4();
        let r_b = Uuid::new_v4();
        let r_c = Uuid::new_v4();

        // R_A holds A shared.
        assert!(locks.enqueue_operation(
            r_a,
            "instance.deploy",
            Some(10),
            Mode::Shared,
            &[node("a")],
            &[],
        ));
        // W_AB wants {A, B} exclusive: waits on A, acquires NONE yet, retains place on both A and B.
        assert!(!locks.enqueue_operation(
            w_ab,
            "node.converge",
            Some(11),
            Mode::Exclusive,
            &[node("a"), node("b")],
            &[],
        ));
        // Later reader on B cannot overtake W_AB on B!
        assert!(!locks.enqueue_operation(
            r_b,
            "instance.deploy",
            Some(12),
            Mode::Shared,
            &[node("b")],
            &[],
        ));
        // Unrelated node C proceeds immediately!
        assert!(locks.enqueue_operation(
            r_c,
            "instance.deploy",
            Some(13),
            Mode::Shared,
            &[node("c")],
            &[],
        ));

        // Once R_A finishes, W_AB acquires both A and B atomically; R_B still waits.
        locks.release(r_a);
        assert!(locks.operation_granted(w_ab));
        assert!(!locks.operation_granted(r_b));

        // Once W_AB finishes, R_B runs.
        locks.release(w_ab);
        assert!(locks.operation_granted(r_b));
        locks.release(r_b);
        locks.release(r_c);
    }

    #[test]
    fn fifo_opposite_transfers_and_cancel_promotion_never_deadlock() {
        let locks = Locks::default();
        let t_ab = Uuid::new_v4();
        let t_ba = Uuid::new_v4();
        let w_a = Uuid::new_v4();
        let t_ba2 = Uuid::new_v4();

        // Opposite shared transfers A->B and B->A run concurrently.
        assert!(locks.enqueue_operation(
            t_ab,
            "instance.transfer",
            Some(1),
            Mode::Shared,
            &[node("a"), node("b")],
            &[],
        ));
        assert!(locks.enqueue_operation(
            t_ba,
            "instance.transfer",
            Some(2),
            Mode::Shared,
            &[node("b"), node("a")],
            &[],
        ));

        // Writer on A queues behind both transfers; later B->A transfer queues behind writer.
        assert!(!locks.enqueue_operation(
            w_a,
            "node.converge",
            Some(3),
            Mode::Exclusive,
            &[node("a")],
            &[],
        ));
        assert!(!locks.enqueue_operation(
            t_ba2,
            "instance.transfer",
            Some(4),
            Mode::Shared,
            &[node("b"), node("a")],
            &[],
        ));

        // Cancelling waiting exclusive W_A immediately promotes T_BA2 alongside T_AB and T_BA!
        locks.release(w_a);
        assert!(locks.operation_granted(t_ba2));
        locks.release(t_ab);
        locks.release(t_ba);
        locks.release(t_ba2);
    }

    #[tokio::test]
    async fn dropping_a_claim_promotes_and_wakes_waiting_fifo_operation() {
        let locks = Locks::default();
        let claim = locks.try_claim([node("n1")]).unwrap();
        let op = Uuid::new_v4();
        assert!(!locks.enqueue_operation(
            op,
            "instance.deploy",
            Some(1),
            Mode::Shared,
            &[node("n1")],
            &[],
        ));
        let waiter = {
            let locks = locks.clone();
            tokio::spawn(async move {
                locks.acquire_operation(op).await;
                true
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(claim);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .expect("waiter woke after claim dropped")
                .unwrap()
        );
        locks.release(op);
    }
}
