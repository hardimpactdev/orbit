//! The deterministic merge of one thread's shared tabs.
//!
//! The wire types and their safety rules are the contract's (`threadTabs`, which the Hub checks with
//! the same code). This module only decides which tabs, order and selection come out when two
//! devices changed a thread.

pub use conn_hub_api::contract::thread_tabs::*;

use crate::layout::{MISSION_CONTROL_ADDON_ID, RETIRED_PULL_REQUEST_ADDON_ID};

/// An id no other tab on any device has.
#[must_use]
pub fn random_tab_id() -> TabId {
    TabId::from_random(uuid::Uuid::new_v4().as_u128())
}

/// Reads the tabs of the retired Pull requests surface as Mission Control's tab, which shows pull
/// requests now. Older saved files and older apps still have them; nothing here writes them again.
///
/// - All of them join one Mission Control tab, in the first one's place. Other tabs stay.
/// - It points where the selected one of them did, else where Mission Control already did, else at
///   the saved pull request. A saved inbox named no pull request, so it points nowhere.
/// - The retired tabs count as closed, so a merge brings none of them back.
/// - A retired tab that an older app closed is this one here, so it counts as closed too, unless
///   Mission Control has a tab of its own next to it.
///
/// Answers the ids of the tabs that joined and the id of the one that stands for them. Reading twice
/// changes nothing more.
pub fn translate_retired_tabs(thread: &mut ThreadTabs) -> Option<(Vec<TabId>, TabId)> {
    let retired = |tab: &Tab| match &tab.kind {
        TabKind::PullRequests => true,
        TabKind::Addon(id) => id == RETIRED_PULL_REQUEST_ADDON_ID,
        _ => false,
    };
    let kind = TabKind::Addon(MISSION_CONTROL_ADDON_ID.to_owned());
    let own = thread.tabs.iter().position(|tab| tab.kind == kind);
    let Some(first) = thread.tabs.iter().position(retired) else {
        if own.is_none() {
            close_with_retired_tab(&mut thread.closed, &kind);
        }
        return None;
    };
    let place = own.map_or(first, |own| own.min(first));
    let selected = thread.selected.take();
    let (joined, mut tabs): (Vec<Tab>, Vec<Tab>) = std::mem::take(&mut thread.tabs)
        .into_iter()
        .partition(|tab| tab.kind == kind || retired(tab));

    let points = |tab: &Tab| match &tab.destination {
        Some(Destination::PullRequest {
            host,
            repository,
            number,
        }) => mission_control_pull_request(host.as_str(), repository.as_str(), number.get()),
        other => other.clone(),
    };
    let was_selected = |tab: &&Tab| selected.as_ref() == Some(&tab.id);
    let own = joined.iter().find(|tab| tab.kind == kind);
    let destination = joined
        .iter()
        .find(was_selected)
        .and_then(points)
        .or_else(|| own.and_then(points))
        .or_else(|| joined.iter().find_map(points));
    let id = own
        .map(|tab| tab.id.clone())
        .or_else(|| TabId::new(&kind.name()))
        .unwrap_or_else(random_tab_id);
    let gone: Vec<TabId> = joined
        .iter()
        .filter(|tab| retired(tab))
        .map(|tab| tab.id.clone())
        .collect();
    let ids = joined.iter().map(|tab| tab.id.clone()).collect();

    thread.selected = if joined.iter().any(|tab| was_selected(&tab)) {
        Some(id.clone())
    } else {
        selected
    };
    tabs.insert(
        place,
        Tab {
            id: id.clone(),
            kind: kind.clone(),
            title: own.and_then(|tab| tab.title.clone()),
            destination,
        },
    );
    thread.tabs = tabs;
    thread
        .closed
        .retain(|closed| *closed != id && !gone.contains(closed));
    thread.closed.splice(0..0, gone.iter().cloned());
    thread.closed.truncate(MAX_CLOSED);
    Some((ids, id))
}

/// Adds the tab of `kind` to `closed` when a retired tab, which reads as it, is there.
fn close_with_retired_tab(closed: &mut Vec<TabId>, kind: &TabKind) {
    let retired_addon = TabKind::Addon(RETIRED_PULL_REQUEST_ADDON_ID.to_owned());
    let retired = [TabKind::PullRequests.name(), retired_addon.name()];
    // Every device names a tab that opens once after its kind.
    let at = closed
        .iter()
        .position(|id| retired.iter().any(|name| name == id.as_str()));
    if let Some(at) = at
        && let Some(id) = TabId::new(&kind.name())
        && !closed.contains(&id)
    {
        closed.insert(at, id);
        closed.truncate(MAX_CLOSED);
    }
}

/// Mission Control's route to one pull request, which it resolves with or without a local project.
/// `None` for a repository that is not `<owner>/<name>`, which the route cannot name.
#[must_use]
pub fn mission_control_pull_request(
    host: &str,
    repository: &str,
    number: u64,
) -> Option<Destination> {
    let (owner, name) = repository.split_once('/')?;
    if name.contains('/') {
        return None;
    }
    Destination::route(&format!("/#/pull-requests/{host}/{owner}/{name}/{number}"))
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
