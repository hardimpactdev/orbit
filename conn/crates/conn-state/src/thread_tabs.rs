//! The deterministic merge of one thread's shared tabs.
//!
//! The wire types and their safety rules are the contract's (`threadTabs`, which the Hub checks with
//! the same code). This module only decides which tabs, order and selection come out when two
//! devices changed a thread.

pub use conn_hub_api::contract::thread_tabs::*;

/// An id no other tab on any device has.
#[must_use]
pub fn random_tab_id() -> TabId {
    TabId::from_random(uuid::Uuid::new_v4().as_u128())
}

/// Merges `local` with `remote`, both changed from `base`, the last state this device shared.
///
/// - **Open or closed:** the side that changed it wins, so a close beats an edit of the same tab. A
///   tab that is only missing from `remote` was not closed: just [`ThreadTabs::closed`] says so. A
///   tab in `base` that is missing from `local` was closed here.
/// - **Title and destination, each on its own:** the side that changed it wins. When both did,
///   `local` wins, as in the profile's other sections: the later writer, whose result both keep.
/// - **Order:** each pair of tabs stands as the side that swapped it left it, so moves of different
///   tabs all count. Where the moves contradict each other, `remote`'s order stands. A tab one side
///   added follows its nearest neighbour there.
/// - **Selection:** `local`'s when it changed it, else `remote`'s. When that tab is not open, the
///   other side's, else the first: only an empty strip has none.
///
/// Without a `base` nothing counts as closed: the result is the union by tab id, and `remote`'s
/// version of a shared tab stands. Without a `remote`, only `local` changed. When `local` equals
/// `base`, the result is `remote` plus any tab `remote` does not know about.
#[must_use]
pub fn merge_thread_tabs(
    base: Option<&ThreadTabs>,
    local: &ThreadTabs,
    remote: Option<&ThreadTabs>,
) -> ThreadTabs {
    let Some(remote) = remote.or(base) else {
        return local.clone();
    };
    let closed_here =
        |id: &TabId| base.is_some_and(|b| b.tab(id).is_some()) && local.tab(id).is_none();
    let closed_there =
        |id: &TabId| remote.closed.contains(id) && base.is_some_and(|b| b.tab(id).is_some());
    let merged = |id: &TabId| -> Option<Tab> {
        match (local.tab(id), remote.tab(id)) {
            (Some(mine), Some(theirs)) => {
                Some(merge_tab(base.and_then(|b| b.tab(id)), mine, theirs))
            }
            (Some(mine), None) => (!closed_there(id)).then(|| mine.clone()),
            (None, Some(theirs)) => (!closed_here(id)).then(|| theirs.clone()),
            (None, None) => None,
        }
    };

    let mut order = merge_order(base, local, remote);
    for side in [remote, local] {
        for (index, tab) in side.tabs.iter().enumerate() {
            if order.contains(&&tab.id) || merged(&tab.id).is_none() {
                continue;
            }
            let after = side.tabs[..index]
                .iter()
                .rev()
                .find_map(|before| order.iter().position(|placed| **placed == before.id));
            order.insert(after.map_or(0, |at| at + 1), &tab.id);
        }
    }
    let tabs: Vec<Tab> = order.into_iter().filter_map(merged).collect();

    let wanted = match base {
        Some(base) if local.selected != base.selected => [&local.selected, &remote.selected],
        _ => [&remote.selected, &local.selected],
    };
    let is_open = |id: &&TabId| tabs.iter().any(|tab| tab.id == **id);
    let selected = wanted
        .into_iter()
        .flatten()
        .find(is_open)
        .or(tabs.first().map(|tab| &tab.id))
        .cloned();

    let mut closed: Vec<TabId> = base
        .into_iter()
        .flat_map(|base| &base.tabs)
        .map(|tab| &tab.id)
        .filter(|id| closed_here(id) && !remote.closed.contains(id))
        .chain(&remote.closed)
        .filter(|id| !is_open(id))
        .cloned()
        .collect();
    closed.truncate(MAX_CLOSED);

    ThreadTabs {
        environment_id: local.environment_id.clone(),
        thread_id: local.thread_id.clone(),
        tabs,
        selected,
        closed,
    }
}

fn merge_tab(base: Option<&Tab>, mine: &Tab, theirs: &Tab) -> Tab {
    fn pick<T: PartialEq + Clone>(base: Option<&T>, mine: &T, theirs: &T) -> T {
        let changed_here = base.is_some_and(|base| base != mine);
        if changed_here { mine } else { theirs }.clone()
    }
    // A tab keeps its kind for life, and its destination belongs to that kind.
    if mine.kind != theirs.kind {
        return theirs.clone();
    }
    Tab {
        id: theirs.id.clone(),
        kind: theirs.kind.clone(),
        title: pick(base.map(|b| &b.title), &mine.title, &theirs.title),
        destination: pick(
            base.map(|b| &b.destination),
            &mine.destination,
            &theirs.destination,
        ),
    }
}

/// The tabs both sides have open, in their merged order.
fn merge_order<'a>(
    base: Option<&ThreadTabs>,
    local: &ThreadTabs,
    remote: &'a ThreadTabs,
) -> Vec<&'a TabId> {
    struct Place<'a> {
        id: &'a TabId,
        base: Option<usize>,
        local: usize,
    }
    let position = |side: &ThreadTabs, id: &TabId| side.tabs.iter().position(|tab| tab.id == *id);
    // In `remote`'s order, so a place's index is its position there.
    let places: Vec<Place<'a>> = remote
        .tabs
        .iter()
        .filter_map(|tab| {
            Some(Place {
                id: &tab.id,
                base: base.and_then(|base| position(base, &tab.id)),
                local: position(local, &tab.id)?,
            })
        })
        .collect();
    // Only two sides, so a pair both swapped stands the same way in both.
    let swapped_here = |a: usize, b: usize| {
        let (a, b) = (&places[a], &places[b]);
        a.base
            .zip(b.base)
            .is_some_and(|(in_a, in_b)| (in_a < in_b) != (a.local < b.local))
    };
    let stands_before = |a: usize, b: usize| {
        if swapped_here(a, b) {
            places[a].local < places[b].local
        } else {
            a < b
        }
    };
    let mut left: Vec<usize> = (0..places.len()).collect();
    let moved_here = |left: &[usize]| {
        left.iter()
            .any(|a| left.iter().any(|b| a < b && swapped_here(*a, *b)))
    };
    let mut order = Vec::with_capacity(places.len());
    if moved_here(&left) {
        while let Some(leader) = left
            .iter()
            .copied()
            .max_by_key(|a| left.iter().filter(|b| stands_before(*a, **b)).count())
        {
            // The leader, and every tab that contradicting moves put before it in a circle.
            let mut circle = vec![leader];
            let mut at = 0;
            while let Some(&member) = circle.get(at) {
                for other in &left {
                    if !circle.contains(other) && stands_before(*other, member) {
                        circle.push(*other);
                    }
                }
                at += 1;
            }
            let next = circle.into_iter().min().unwrap_or(leader);
            left.retain(|place| *place != next);
            order.push(places[next].id);
        }
    } else {
        order.extend(places.iter().map(|place| place.id));
    }
    order
}
