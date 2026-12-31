//! Which comes first on a node: the paths that Operations open to it, or its switch to strict access.
//!
//! - Whoever opens a path takes a [`PathAdmission`] of every node it leads to, all of them at once, and keeps it until the order
//!   that uses the path is answered. Any number of them share a node.
//! - A switch to strict access is announced before it waits for anything ([`Locks::begin_strict_switch`]). From then on nobody
//!   else is admitted. It waits for the admissions given before ([`StrictSwitch::first`]), so it never comes between the check of a
//!   path and its use, and its snapshot has every path that they opened.
//! - An Operation that itself waits for a switch holds up no other one ([`Locks::yield_paths`]): two of them, each admitted where
//!   the other one waits, would never end. It gets back what it had together with the rest.
//! - Whoever holds an admission waits for no lock that somebody can hold who waits for a switch: a Cluster or a node's Route sends come
//!   first, then the admission.
//!
//! What is on record of a switch, also after a Hub restart, is its caller's to look at (`firewall::paths`).

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use super::Locks;
use crate::node_id::NodeId;

/// The admissions and the announced switches of every node.
#[derive(Default)]
pub(super) struct Order {
    admitted: HashMap<NodeId, Vec<Admitted>>,
    /// The switches to strict access that were announced and are not on record yet.
    switches: HashMap<NodeId, u32>,
    /// The Operations that wait for a switch.
    yielding: HashSet<Uuid>,
    /// Counts the announced switches and their ends.
    changes: u64,
    next: u64,
}

struct Admitted {
    /// None for what an Operation got back after a Hub restart ([`Locks::restore_paths`]).
    id: Option<u64>,
    operation: Option<Uuid>,
}

impl Order {
    fn has(&self, operation: Uuid, node: NodeId) -> bool {
        let admitted = self.admitted.get(&node).into_iter().flatten();
        admitted
            .into_iter()
            .any(|one| one.operation == Some(operation))
    }

    /// Whether an announced switch of `node` comes before `operation`. One that waits for that very Operation does not.
    fn is_behind_switch(&self, operation: Option<Uuid>, node: NodeId) -> bool {
        let first = operation.is_some_and(|id| !self.yielding.contains(&id) && self.has(id, node));
        self.switches.contains_key(&node) && !first
    }

    /// Whether anybody is admitted to `node` who does not wait for a switch in turn.
    fn is_in_use(&self, node: NodeId) -> bool {
        let waits = |one: &Admitted| one.operation.is_some_and(|id| self.yielding.contains(&id));
        let mut admitted = self.admitted.get(&node).into_iter().flatten();
        admitted.any(|one| !waits(one))
    }

    fn retain(&mut self, keep: impl Fn(&Admitted) -> bool) {
        self.admitted.retain(|_, admitted| {
            admitted.retain(&keep);
            !admitted.is_empty()
        });
    }

    /// Ends everything of `operation`.
    pub(super) fn release(&mut self, operation: Uuid) {
        self.retain(|one| one.operation != Some(operation));
        self.yielding.remove(&operation);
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

    /// Admits `operation` to all of `nodes`, or to none: while a switch of one of them, or of one that it was admitted to before, comes
    /// first, and when [`Self::strict_switches`] is not `seen` any more.
    pub fn admit_paths(
        &self,
        operation: Option<Uuid>,
        nodes: impl IntoIterator<Item = NodeId>,
        seen: u64,
    ) -> Option<PathAdmission> {
        let nodes: HashSet<NodeId> = nodes.into_iter().collect();
        let had = self.admitted_paths(operation);
        let id = self.order(|order| {
            let mut all = nodes.iter().chain(&had);
            if order.changes != seen || all.any(|node| order.is_behind_switch(operation, *node)) {
                return None;
            }
            if let Some(operation) = operation {
                order.yielding.remove(&operation);
            }
            order.next += 1;
            for node in nodes {
                let admitted = order.admitted.entry(node).or_default();
                let id = Some(order.next);
                admitted.push(Admitted { id, operation });
            }
            Some(order.next)
        })?;
        Some(PathAdmission {
            locks: self.clone(),
            id,
        })
    }

    /// The nodes that `operation` is admitted to.
    pub fn admitted_paths(&self, operation: Option<Uuid>) -> Vec<NodeId> {
        let Some(operation) = operation else {
            return Vec::new();
        };
        self.order(|order| {
            let nodes = order.admitted.keys().copied();
            nodes.filter(|node| order.has(operation, *node)).collect()
        })
    }

    /// Lets the switches go first that wait for `operation`, until it is admitted again: it waits for one itself.
    pub fn yield_paths(&self, operation: Uuid) {
        self.order(|order| order.yielding.insert(operation));
        self.changed();
    }

    /// Gives `operation` back, after a Hub restart, the admissions to `nodes` that it had, before a switch can be announced. It keeps
    /// them until [`Self::end_restored_paths`], or its end.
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

    /// Ends what [`Self::restore_paths`] gave back.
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
    /// Waits until nobody uses an admission to the node any more that was given before the switch was announced.
    pub async fn first(&self) {
        let free = || {
            let in_use = self.locks.order(|order| order.is_in_use(self.node));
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
        assert_eq!(
            locks.admitted_paths(Some(c)),
            [],
            "all of its nodes, or none"
        );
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

    /// Each of two Operations is admitted where the other one has to wait.
    #[tokio::test]
    async fn operations_that_wait_for_each_others_switch_do_not_deadlock() {
        let locks = Locks::default();
        let [a, b] = [(); 2].map(|()| Uuid::new_v4());
        let _a = admit(&locks, a, &[node(1)]).unwrap();
        let _b = admit(&locks, b, &[node(2)]).unwrap();
        let (one, two) = (
            locks.begin_strict_switch(node(1)),
            locks.begin_strict_switch(node(2)),
        );
        assert!(admit(&locks, a, &[node(2)]).is_none());
        locks.yield_paths(a);
        assert!(is_first(&one).await && !is_first(&two).await);
        // What it had waits for the switch that it let go first, too.
        assert!(admit(&locks, a, &[node(3)]).is_none());
        assert!(admit(&locks, b, &[node(1)]).is_none());
        locks.yield_paths(b);
        assert!(is_first(&two).await);
        drop((one, two));
        let again = admit(&locks, a, &[node(2)]).unwrap();
        let next = locks.begin_strict_switch(node(1));
        assert!(!is_first(&next).await, "it has its former admission again");
        drop(again);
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
    }
}
