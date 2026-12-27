//! The deterministic merge of one thread's shared tabs.
//!
//! The wire types and their safety rules are the contract's (`threadTabs`, which the Hub checks with
//! the same code). This module only decides which tabs, order and selection come out when two
//! devices changed a thread.

use std::collections::HashSet;

pub use conn_hub_api::contract::thread_tabs::*;

/// Merges `local` with `remote`, both changed from `base`, the last state this device shared.
///
/// - **Open or closed:** the side that changed it wins, so a close beats an edit of the same tab. A
///   tab that is only missing from `remote` was not closed: just [`ThreadTabs::closed`] says so. A
///   tab in `base` that is missing from `local` was closed here.
/// - **Title and destination, each on its own:** the side that changed it wins. When both did,
///   `local` wins, as in the profile's other sections: the later writer, whose result both keep.
/// - **Order:** `remote`'s, unless only `local` reordered. A tab one side added follows its nearest
///   neighbour there.
/// - **Selection:** `local`'s when it changed it, else `remote`'s. When that tab is closed, the
///   other side's, else the first.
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

    let reordered = |side: &ThreadTabs| base.is_some_and(|base| !same_order(base, side));
    let (first, second) = if reordered(local) && !reordered(remote) {
        (local, remote)
    } else {
        (remote, local)
    };
    let mut tabs: Vec<Tab> = first.tabs.iter().filter_map(|t| merged(&t.id)).collect();
    for (index, tab) in second.tabs.iter().enumerate() {
        if first.tab(&tab.id).is_some() {
            continue;
        }
        let Some(tab) = merged(&tab.id) else { continue };
        let after = second.tabs[..index]
            .iter()
            .rev()
            .find_map(|before| tabs.iter().position(|placed| placed.id == before.id));
        tabs.insert(after.map_or(0, |at| at + 1), tab);
    }

    let (wanted, other) = match base {
        Some(base) if local.selected != base.selected => (&local.selected, &remote.selected),
        Some(_) => (&remote.selected, &local.selected),
        None if remote.selected.is_some() => (&remote.selected, &local.selected),
        None => (&local.selected, &remote.selected),
    };
    let is_open = |id: &&TabId| tabs.iter().any(|tab| tab.id == **id);
    let selected = wanted.as_ref().and_then(|wanted| {
        [Some(wanted), other.as_ref()]
            .into_iter()
            .flatten()
            .find(is_open)
            .or(tabs.first().map(|tab| &tab.id))
            .cloned()
    });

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

/// Whether the tabs both sides have stand in the same order.
fn same_order(left: &ThreadTabs, right: &ThreadTabs) -> bool {
    let ids = |side: &ThreadTabs| -> HashSet<TabId> {
        side.tabs.iter().map(|tab| tab.id.clone()).collect()
    };
    let (in_left, in_right) = (ids(left), ids(right));
    let left = left.tabs.iter().filter(|tab| in_right.contains(&tab.id));
    let right = right.tabs.iter().filter(|tab| in_left.contains(&tab.id));
    left.map(|tab| &tab.id).eq(right.map(|tab| &tab.id))
}
