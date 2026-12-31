//! Which comes first on a node: the paths that Operations open to it, or its switch to strict access.
//!
//! - Whoever opens a path takes a [`PathAdmission`] of every node it leads to, all of them at once, and keeps it until the last write
//!   that depends on it is done. Any number of them share a node.
//! - A switch to strict access is announced before it waits for anything ([`Locks::begin_strict_switch`]). From then on nobody
//!   else is admitted. It waits for the admissions given before ([`StrictSwitch::first`]), so it never comes between the check of a
//!   path and its use, and its snapshot has every path that they opened.
//! - An admission is never taken away, whatever its holder waits for: a Cluster, a node's Route sends, or another switch. When the one a
//!   switch waits for waits in turn for somebody, that one is before the switch as well ([`is_behind_switch`]). So no two of them wait
//!   for each other: an Operation that holds the Route sends which an admitted one needs is let through, and ends first.
//!
//! What is on record of a switch, also after a Hub restart, is its caller's to look at (`firewall::paths`).

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::{Holder, Key, LockState, Locks};
use crate::node_id::NodeId;
use crate::operations::running_operation;

/// Who waits, holds a claim or is admitted: a running Operation, or a task outside of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Party {
    Operation(Uuid),
    Task(tokio::task::Id),
}

impl Party {
    /// The one that runs now. None outside of any task.
    pub fn current() -> Option<Self> {
        let task = || tokio::task::try_id().map(Self::Task);
        running_operation().map(Self::Operation).or_else(task)
    }
}

/// The admissions, the announced switches and who waits for what.
#[derive(Default)]
pub(super) struct Order {
    admitted: HashMap<NodeId, Vec<Admitted>>,
    /// The switches to strict access that were announced and are not on record yet.
    switches: HashMap<NodeId, u32>,
    waits: Vec<Wait>,
    /// Counts the announced switches and their ends.
    changes: u64,
    next: u64,
}

struct Admitted {
    /// None for one that lasts until its Operation ends, or gives it up ([`Locks::restore_paths`]).
    id: Option<u64>,
    party: Option<Party>,
}

struct Wait {
    id: u64,
    party: Party,
    on: On,
}

/// What somebody waits for.
pub enum On {
    /// All of these are free.
    Keys(Vec<Key>),
    /// No switch of one of these comes first.
    Switches(Vec<NodeId>),
    /// This Operation is over.
    End(Uuid),
}

impl Order {
    fn at(&self, node: NodeId) -> impl Iterator<Item = &Admitted> {
        self.admitted.get(&node).into_iter().flatten()
    }

    fn next(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn retain(&mut self, keep: impl Fn(&Admitted) -> bool) {
        self.admitted.retain(|_, admitted| {
            admitted.retain(&keep);
            !admitted.is_empty()
        });
    }

    /// Ends everything of `operation`.
    pub(super) fn release(&mut self, operation: Uuid) {
        self.retain(|one| one.party != Some(Party::Operation(operation)));
    }
}

/// Whether an announced switch of `node` comes before `party`. It does not when it waits for that very one: because it is admitted
/// there, or because somebody who is waits for it.
fn is_behind_switch(state: &LockState, party: Option<Party>, node: NodeId) -> bool {
    let order = &state.paths;
    if !order.switches.contains_key(&node) {
        return false;
    }
    let Some(party) = party else {
        return true;
    };
    let mut seen = HashSet::new();
    let mut next: Vec<Party> = order.at(node).filter_map(|one| one.party).collect();
    while let Some(first) = next.pop() {
        if first == party {
            return false;
        }
        if !seen.insert(first) {
            continue;
        }
        for wait in order.waits.iter().filter(|wait| wait.party == first) {
            match &wait.on {
                On::Keys(keys) => next.extend(keys.iter().flat_map(|key| holders(state, key))),
                On::Switches(nodes) => {
                    let first = nodes.iter().flat_map(|node| order.at(*node));
                    next.extend(first.filter_map(|one| one.party));
                }
                On::End(operation) => next.push(Party::Operation(*operation)),
            }
        }
    }
    true
}

/// Who holds `key`, or is before others in its queue.
fn holders(state: &LockState, key: &Key) -> Vec<Party> {
    let held = state.held.get(key).into_iter().flatten();
    let held = held.filter_map(|holder| match holder {
        Holder::Claim {
            operation: Some(id),
            ..
        }
        | Holder::Operation { id, .. } => Some(Party::Operation(*id)),
        Holder::Claim { by, .. } => *by,
    });
    let queued = state.queues.get(key).into_iter().flatten();
    held.chain(queued.map(|entry| Party::Operation(entry.id)))
        .collect()
}

impl Locks {
    fn order<T>(&self, with: impl FnOnce(&mut Order) -> T) -> T {
        with(&mut self.0.state.lock().expect("locks").paths)
    }

    /// Announces a switch of `node` to strict access until the guard is dropped. Its caller drops it once the switch is on record, or
    /// came to nothing.
    #[must_use]
    pub fn begin_strict_switch(&self, node: NodeId) -> StrictSwitch {
        self.order(|order| {
            *order.switches.entry(node).or_default() += 1;
            order.changes += 1;
        });
        StrictSwitch {
            locks: self.clone(),
            node,
        }
    }

    /// How often a switch was announced, or stopped being that. Records read before it changed may miss one.
    pub fn strict_switches(&self) -> u64 {
        self.order(|order| order.changes)
    }

    /// Whether `party` has to wait for an announced switch of `node`.
    pub fn is_behind_switch(&self, party: Option<Party>, node: NodeId) -> bool {
        let state = self.0.state.lock().expect("locks");
        is_behind_switch(&state, party, node)
    }

    /// Admits `party` to all of `nodes`, or to none: while a switch of one of them comes first, and when [`Self::strict_switches`] is
    /// not `seen` any more.
    pub fn admit_paths(
        &self,
        party: Option<Party>,
        nodes: impl IntoIterator<Item = NodeId>,
        seen: u64,
    ) -> Option<PathAdmission> {
        let nodes: HashSet<NodeId> = nodes.into_iter().collect();
        let mut state = self.0.state.lock().expect("locks");
        let behind = |node: &NodeId| is_behind_switch(&state, party, *node);
        if state.paths.changes != seen || nodes.iter().any(behind) {
            return None;
        }
        let id = state.paths.next();
        for node in nodes {
            let admitted = state.paths.admitted.entry(node).or_default();
            admitted.push(Admitted {
                id: Some(id),
                party,
            });
        }
        Some(PathAdmission {
            locks: self.clone(),
            id,
        })
    }

    /// Whether `operation` is admitted to anything.
    pub fn has_paths(&self, operation: Uuid) -> bool {
        let party = Some(Party::Operation(operation));
        self.order(|order| order.admitted.values().flatten().any(|a| a.party == party))
    }

    /// Gives `operation` the admissions to `nodes` until [`Self::end_restored_paths`], or its end: those that it had before a Hub
    /// restart, before a switch can be announced.
    pub fn restore_paths(&self, operation: Uuid, nodes: impl IntoIterator<Item = NodeId>) {
        let party = Some(Party::Operation(operation));
        self.order(|order| {
            for node in nodes {
                let admitted = order.admitted.entry(node).or_default();
                admitted.push(Admitted { id: None, party });
            }
        });
    }

    /// Ends what [`Self::restore_paths`] gave.
    pub fn end_restored_paths(&self, operation: Uuid) {
        let party = Some(Party::Operation(operation));
        self.order(|order| order.retain(|one| one.id.is_some() || one.party != party));
        self.changed();
    }

    /// Says what `party` waits for, until the answer is dropped. Whoever that puts before a switch finds out.
    pub(crate) fn waiting(&self, party: Option<Party>, on: On) -> Option<Waiting> {
        let party = party?;
        let id = self.order(|order| {
            let id = order.next();
            order.waits.push(Wait { id, party, on });
            id
        });
        self.changed();
        Some(Waiting {
            locks: self.clone(),
            id,
        })
    }
}

/// Somebody waits ([`Locks::waiting`]).
pub(crate) struct Waiting {
    locks: Locks,
    id: u64,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let id = self.id;
        self.locks
            .order(|order| order.waits.retain(|wait| wait.id != id));
    }
}

/// An announced switch to strict access.
pub struct StrictSwitch {
    locks: Locks,
    node: NodeId,
}

impl StrictSwitch {
    /// Waits until nobody is admitted to the node any more.
    pub async fn first(&self) {
        let free = || {
            let in_use = self
                .locks
                .order(|order| order.at(self.node).next().is_some());
            if in_use { Err(()) } else { Ok(()) }
        };
        let free = self.locks.wait_until(None, free).await;
        free.expect("an untimed wait ends when the node is free");
    }
}

impl Drop for StrictSwitch {
    fn drop(&mut self) {
        self.locks.order(|order| {
            order.changes += 1;
            if let Some(count) = order.switches.get_mut(&self.node) {
                *count -= 1;
                if *count == 0 {
                    order.switches.remove(&self.node);
                }
            }
        });
        self.locks.changed();
    }
}

/// The right to use paths to some nodes before their next switch to strict access, until it is dropped.
#[must_use = "a switch to strict access can come first as soon as the admission is dropped"]
pub struct PathAdmission {
    locks: Locks,
    id: u64,
}

impl Drop for PathAdmission {
    fn drop(&mut self) {
        let id = Some(self.id);
        self.locks.order(|order| order.retain(|one| one.id != id));
        self.locks.changed();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::locks::ResourceKind;

    fn node(last: u8) -> NodeId {
        let id = format!("00000000-0000-4000-8000-0000000000{last:02x}");
        id.parse().unwrap()
    }

    fn parties<const N: usize>() -> [Party; N] {
        [(); N].map(|()| Party::Operation(Uuid::new_v4()))
    }

    fn admit(locks: &Locks, party: Party, nodes: &[NodeId]) -> Option<PathAdmission> {
        let nodes = nodes.iter().copied();
        locks.admit_paths(Some(party), nodes, locks.strict_switches())
    }

    /// Whether the switch can go on now.
    async fn is_first(switch: &StrictSwitch) -> bool {
        let first = tokio::time::timeout(Duration::from_millis(20), switch.first());
        first.await.is_ok()
    }

    #[tokio::test]
    async fn a_switch_waits_for_earlier_admissions_and_comes_before_later_ones() {
        let locks = Locks::default();
        let [a, b, c] = parties();
        let first = admit(&locks, a, &[node(1), node(2)]).unwrap();
        let second = admit(&locks, b, &[node(1)]).unwrap();
        let switch = locks.begin_strict_switch(node(1));
        assert!(admit(&locks, c, &[node(3), node(1)]).is_none());
        let other = locks.begin_strict_switch(node(3));
        assert!(is_first(&other).await, "all of its nodes, or none");
        drop(other);
        drop(admit(&locks, c, &[node(2)]).expect("another node goes on"));
        // Whoever was first can open more there: the switch waits for them anyway.
        drop(admit(&locks, a, &[node(1)]).expect("it was admitted before"));
        assert!(!is_first(&switch).await);
        drop(first);
        assert!(!is_first(&switch).await);
        drop(second);
        assert!(is_first(&switch).await);
        assert!(admit(&locks, a, &[node(1)]).is_none(), "its turn is over");
        drop(switch);
        assert!(admit(&locks, c, &[node(3), node(1)]).is_some());
    }

    #[test]
    fn records_from_before_a_switch_admit_nobody() {
        let locks = Locks::default();
        let seen = locks.strict_switches();
        drop(locks.begin_strict_switch(node(1)));
        assert!(locks.admit_paths(None, [node(1)], seen).is_none());
        let seen = locks.strict_switches();
        assert!(locks.admit_paths(None, [node(1)], seen).is_some());
    }

    /// Each of two Operations is admitted where the other one has to wait. The second one to wait is before the switch: its switch
    /// waits for the first, which waits for it.
    #[tokio::test]
    async fn operations_that_wait_for_each_others_switch_do_not_deadlock() {
        let locks = Locks::default();
        let [a, b, c] = parties();
        let of_a = admit(&locks, a, &[node(1)]).unwrap();
        let of_b = admit(&locks, b, &[node(2)]).unwrap();
        let one = locks.begin_strict_switch(node(1));
        let two = locks.begin_strict_switch(node(2));
        assert!(admit(&locks, a, &[node(2)]).is_none());
        assert!(admit(&locks, b, &[node(1)]).is_none());
        let waits = locks.waiting(Some(a), On::Switches(vec![node(2)]));
        assert!(admit(&locks, c, &[node(1)]).is_none(), "nobody waits for c");
        let more = admit(&locks, b, &[node(1)]).expect("a waits for b");
        assert!(!is_first(&one).await && !is_first(&two).await);
        drop((more, of_b));
        assert!(
            is_first(&two).await && !is_first(&one).await,
            "a kept its own"
        );
        drop((two, waits));
        drop((admit(&locks, a, &[node(2)]).unwrap(), of_a));
        assert!(is_first(&one).await);
    }

    /// An admitted Operation needs a lock whose holder waits for the switch, also over another one that waits for a lock.
    #[tokio::test]
    async fn whoever_an_admitted_operation_waits_for_comes_before_the_switch() {
        let locks = Locks::default();
        let [a, b, c, d] = parties();
        let key = |name: &str| Key::new(ResourceKind::RouteSend, name);
        let _admitted = admit(&locks, a, &[node(1)]).unwrap();
        let claims = [(b, "x"), (c, "y")].map(|(party, name)| {
            let claim = locks.try_claim([key(name)]).unwrap();
            let Party::Operation(id) = party else {
                unreachable!()
            };
            locks.attach_claim_to_operation(id, claim);
            id
        });
        let _switch = locks.begin_strict_switch(node(1));
        for party in [b, c, d] {
            assert!(locks.is_behind_switch(Some(party), node(1)));
        }
        let first = locks.waiting(Some(a), On::Keys(vec![key("x")]));
        assert!(!locks.is_behind_switch(Some(b), node(1)));
        assert!(locks.is_behind_switch(Some(c), node(1)));
        let second = locks.waiting(Some(b), On::Keys(vec![key("y")]));
        assert!(!locks.is_behind_switch(Some(c), node(1)));
        assert!(locks.is_behind_switch(Some(d), node(1)));
        drop(second);
        assert!(locks.is_behind_switch(Some(c), node(1)));
        drop(first);
        assert!(locks.is_behind_switch(Some(b), node(1)));
        for id in claims {
            locks.release(id);
        }
    }

    #[tokio::test]
    async fn an_operation_gets_its_admissions_back_until_it_ends() {
        let locks = Locks::default();
        let [a, b] = [(); 2].map(|()| Uuid::new_v4());
        locks.restore_paths(a, [node(1)]);
        locks.restore_paths(b, [node(1)]);
        let switch = locks.begin_strict_switch(node(1));
        let again = admit(&locks, Party::Operation(a), &[node(1)]).expect("it was first");
        locks.end_restored_paths(a);
        locks.release(b);
        assert!(!is_first(&switch).await);
        drop(again);
        assert!(is_first(&switch).await);
        assert!(!locks.has_paths(a));
    }
}
