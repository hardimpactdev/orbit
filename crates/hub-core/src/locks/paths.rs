//! Which comes first on a node: the paths that Operations open to it, or its switch to strict access.
//!
//! - Whoever opens a path takes a [`PathAdmission`] of every node it leads to, all of them at once, and keeps it until the last write
//!   that depends on it is done. Any number of them share a node.
//! - A switch to strict access is announced before it waits for anything ([`Locks::begin_strict_switch`]). From then on nobody
//!   else is admitted. It waits for the admissions given before ([`StrictSwitch::first`]), so it never comes between the check of a
//!   path and its use, and its snapshot has every path that they opened.
//! - An admission is never taken away, and nobody else is let through because of one. So whoever waits for a switch must not have anything
//!   that the holder of an admission can need: neither a Cluster nor a node's Route sends ([`Locks::obstructs`]), nor an admission of
//!   its own. It lets go of those claims first, waits, and starts again (`firewall::paths::unlocked`). The holder of an admission can
//!   wait for both, and the switch behind it comes when that is done.
//!
//! What is on record of a switch, also after a Hub restart, is its caller's to look at (`firewall::paths`).

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::{Holder, Locks, ResourceKind};
use crate::node_id::NodeId;

/// The admissions and the announced switches of every node.
#[derive(Default)]
pub(super) struct Order {
    admitted: HashMap<NodeId, Vec<Admitted>>,
    /// The switches to strict access that were announced and are not on record yet.
    switches: HashMap<NodeId, u32>,
    /// Counts the announced switches and their ends.
    changes: u64,
    next: u64,
}

struct Admitted {
    /// None for one that lasts until its Operation ends, or gives it up ([`Locks::restore_paths`]).
    id: Option<u64>,
    operation: Option<Uuid>,
}

impl Order {
    fn at(&self, node: NodeId) -> impl Iterator<Item = &Admitted> {
        self.admitted.get(&node).into_iter().flatten()
    }

    fn retain(&mut self, keep: impl Fn(&Admitted) -> bool) {
        self.admitted.retain(|_, admitted| {
            admitted.retain(&keep);
            !admitted.is_empty()
        });
    }

    fn has(&self, operation: Option<Uuid>, node: NodeId) -> bool {
        operation.is_some() && self.at(node).any(|one| one.operation == operation)
    }

    /// Whether an announced switch of `node` comes before `operation`: it does, unless it waits for that very one, which is admitted there.
    fn is_behind_switch(&self, operation: Option<Uuid>, node: NodeId) -> bool {
        self.switches.contains_key(&node) && !self.has(operation, node)
    }

    /// Ends everything of `operation`.
    pub(super) fn release(&mut self, operation: Uuid) {
        self.retain(|one| one.operation != Some(operation));
    }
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

    /// Whether `operation` has to wait for an announced switch of `node`.
    pub fn is_behind_switch(&self, operation: Option<Uuid>, node: NodeId) -> bool {
        self.order(|order| order.is_behind_switch(operation, node))
    }

    /// Admits `operation` to all of `nodes`, or to none: while a switch of one of them comes first, and when [`Self::strict_switches`] is
    /// not `seen` any more.
    pub fn admit_paths(
        &self,
        operation: Option<Uuid>,
        nodes: impl IntoIterator<Item = NodeId>,
        seen: u64,
    ) -> Option<PathAdmission> {
        let nodes: HashSet<NodeId> = nodes.into_iter().collect();
        let id = self.order(|order| {
            let mut all = nodes.iter();
            if order.changes != seen || all.any(|node| order.is_behind_switch(operation, *node)) {
                return None;
            }
            order.next += 1;
            let id = Some(order.next);
            for node in nodes {
                let admitted = order.admitted.entry(node).or_default();
                admitted.push(Admitted { id, operation });
            }
            id
        })?;
        Some(PathAdmission {
            locks: self.clone(),
            id,
        })
    }

    /// What `operation` has that an admitted one can wait for, or a switch: then it must not wait for a switch itself. A Cluster that an
    /// Operation keeps until it ends does not count: no move of a Route is admitted beside it.
    pub fn obstructs(&self, operation: Uuid) -> bool {
        let state = self.0.state.lock().expect("locks");
        let claimed = state.held.iter().any(|(key, holders)| {
            matches!(key.0, ResourceKind::Cluster | ResourceKind::RouteSend)
                && holders.iter().any(|holder| {
                    matches!(holder, Holder::Claim { operation: None, by, .. } if *by == Some(operation))
                })
        });
        let mut admitted = state.paths.admitted.values().flatten();
        claimed || admitted.any(|one| one.operation == Some(operation))
    }

    /// Gives `operation` the admissions to `nodes` until [`Self::end_restored_paths`], or its end: those that it had before a Hub
    /// restart, before a switch can be announced.
    pub fn restore_paths(&self, operation: Uuid, nodes: impl IntoIterator<Item = NodeId>) {
        self.order(|order| {
            for node in nodes {
                order.admitted.entry(node).or_default().push(Admitted {
                    id: None,
                    operation: Some(operation),
                });
            }
        });
    }

    /// Ends what [`Self::restore_paths`] gave.
    pub fn end_restored_paths(&self, operation: Uuid) {
        self.order(|order| {
            order.retain(|one| one.id.is_some() || one.operation != Some(operation));
        });
        self.changed();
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
    use crate::locks::Key;

    fn node(last: u8) -> NodeId {
        let id = format!("00000000-0000-4000-8000-0000000000{last:02x}");
        id.parse().unwrap()
    }

    fn admit(locks: &Locks, operation: Uuid, nodes: &[NodeId]) -> Option<PathAdmission> {
        let nodes = nodes.iter().copied();
        locks.admit_paths(Some(operation), nodes, locks.strict_switches())
    }

    /// Whether the switch can go on now.
    async fn is_first(switch: &StrictSwitch) -> bool {
        let first = tokio::time::timeout(Duration::from_millis(20), switch.first());
        first.await.is_ok()
    }

    #[tokio::test]
    async fn a_switch_waits_for_earlier_admissions_and_comes_before_later_ones() {
        let locks = Locks::default();
        let [a, b, c] = [(); 3].map(|()| Uuid::new_v4());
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

    /// An admitted Operation can need what another one holds. That lets nobody through: whoever holds it has to let go before it waits.
    #[test]
    fn a_lock_that_an_admitted_operation_needs_lets_nobody_through() {
        let locks = Locks::default();
        let [a, b, cluster] = [(); 3].map(|()| Uuid::new_v4());
        let key = |kind, name: &str| Key::new(kind, name);
        let admitted = admit(&locks, a, &[node(1)]).unwrap();
        assert!(locks.obstructs(a));
        let _switch = locks.begin_strict_switch(node(1));
        let sends = locks.claim_by(Some(b), [key(ResourceKind::RouteSend, "x")]);
        assert!(locks.obstructs(b));
        assert!(locks.is_behind_switch(Some(b), node(1)));
        assert!(admit(&locks, b, &[node(1)]).is_none());
        drop(sends);
        assert!(!locks.obstructs(b));
        drop(admitted);
        assert!(!locks.obstructs(a));
        // A change of the Cluster has it all the time, and no move of a Route beside it.
        let own = locks.claim_by(None, [key(ResourceKind::Cluster, "1")]);
        locks.attach_claim_to_operation(cluster, own.unwrap());
        assert!(!locks.obstructs(cluster));
    }

    #[tokio::test]
    async fn an_operation_gets_its_admissions_back_until_it_ends() {
        let locks = Locks::default();
        let [a, b] = [(); 2].map(|()| Uuid::new_v4());
        locks.restore_paths(a, [node(1)]);
        locks.restore_paths(b, [node(1)]);
        let switch = locks.begin_strict_switch(node(1));
        let again = admit(&locks, a, &[node(1)]).expect("it was first");
        locks.end_restored_paths(a);
        locks.release(b);
        assert!(!is_first(&switch).await);
        drop(again);
        assert!(is_first(&switch).await);
        assert!(!locks.obstructs(a));
    }
}
