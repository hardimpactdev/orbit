//! Which websocket listener each side of an attached Instance was given while the Hub that gave it did not keep that
//! (`websocket_app_targets.listener_node`): before the upgrade that begins to, and while an earlier release serves after it
//! ([`super::kept_access`]).
//!
//! Such a Hub never recorded the choice, but it is a function of what it did record. Every change that gave a container its
//! access took the listener on the container's own node, or else the first active one by name (`attach::listener_for`). The
//! Operations say when each of those changes ran, and when each `websocket` role came and went. So:
//!
//! - [`Timeline`] is what one node's role can have been at any time, from its Operations and its status now.
//! - [`Evidence::picks`] is every listener that a change in some span of time can have chosen.
//! - [`Evidence::given`] follows the containers of one Instance through its changes ([`Container`]). A split Instance's worker has
//!   two of them, the release that serves and the retained one, and a rollback trades their places. What is on record holds up to
//!   the last change that a Hub finished which keeps it.
//!
//! One possible listener is an answer. Several are not: [`recover`] records that side as unresolved, and nobody guesses. The last
//! listener that it had for certain, and can still have, stays on record beside that.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use laravel::db::{Row, Transaction};
use serde_json::Value;

use super::Result;
use super::kept_access::{KEPT, RECORDED, TAKEN_IN};
use super::websockets::Side;
use crate::operations::{attach, kind, kinds};

const ROLE: &str = "websocket";

/// A span of time, its ends included.
type Span = (DateTime<Utc>, DateTime<Utc>);

/// Whether a role can have been active, and whether it can have been not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct May {
    active: bool,
    inactive: bool,
}

impl May {
    const ACTIVE: Self = Self {
        active: true,
        inactive: false,
    };
    const INACTIVE: Self = Self {
        active: false,
        inactive: true,
    };
    const EITHER: Self = Self {
        active: true,
        inactive: true,
    };
    const NEITHER: Self = Self {
        active: false,
        inactive: false,
    };

    fn or(self, other: Self) -> Self {
        Self {
            active: self.active || other.active,
            inactive: self.inactive || other.inactive,
        }
    }

    fn and(self, other: Self) -> Self {
        Self {
            active: self.active && other.active,
            inactive: self.inactive && other.inactive,
        }
    }
}

/// What one Operation did to a node's role: what the role can have been before it, and what each of those became.
#[derive(Debug, Clone)]
struct Change {
    operation: String,
    span: Span,
    before: May,
    from_active: May,
    from_inactive: May,
    /// The role was not active while it ran, whatever it was before and after.
    interrupts: bool,
}

impl Change {
    /// What the role can have become.
    fn after(&self, before: May) -> May {
        let before = before.and(self.before);
        let from = |can: bool, to: May| if can { to } else { May::NEITHER };
        from(before.active, self.from_active).or(from(before.inactive, self.from_inactive))
    }

    /// What the role can have been, given what it became.
    fn before(&self, after: May) -> May {
        let leads = |to: May| to.and(after) != May::NEITHER;
        self.before.and(May {
            active: leads(self.from_active),
            inactive: leads(self.from_inactive),
        })
    }
}

/// What a node's `websocket` role can have been over time.
#[derive(Debug)]
struct Timeline {
    changes: Vec<Change>,
    /// Between the changes: one more than there are.
    rests: Vec<May>,
}

impl Timeline {
    /// From the role's `changes`, the oldest first, and what it is now.
    fn new(changes: Vec<Change>, now: May) -> Self {
        let mut rests = vec![May::EITHER];
        for change in &changes {
            rests.push(change.after(*rests.last().expect("one rest")));
        }
        let mut later = now;
        for (at, rest) in rests.iter_mut().enumerate().rev() {
            *rest = rest.and(later);
            if at > 0 {
                later = changes[at - 1].before(*rest);
            }
        }
        // Records that contradict each other say nothing.
        if rests.contains(&May::NEITHER) {
            rests.fill(May::EITHER);
        }
        Self { changes, rests }
    }

    fn within(&self, span: Span) -> May {
        let overlaps = |from: DateTime<Utc>, to: DateTime<Utc>| from <= span.1 && to >= span.0;
        let mut out = May::NEITHER;
        for (at, rest) in self.rests.iter().enumerate() {
            let from = at.checked_sub(1).map(|at| self.changes[at].span.1);
            let to = self.changes.get(at).map(|change| change.span.0);
            let (from, to) = (
                from.unwrap_or(DateTime::<Utc>::MIN_UTC),
                to.unwrap_or(DateTime::<Utc>::MAX_UTC),
            );
            if from <= to && overlaps(from, to) {
                out = out.or(*rest);
            }
        }
        for (at, change) in self.changes.iter().enumerate() {
            if overlaps(change.span.0, change.span.1) {
                out = out.or(self.rests[at]).or(self.rests[at + 1]);
                if change.interrupts {
                    out = out.or(May::INACTIVE);
                }
            }
        }
        out
    }

    /// What the role was right after `operation`, and whether that was the last change.
    fn after(&self, operation: &str) -> Option<(May, bool)> {
        let changed = |change: &Change| change.operation == operation;
        let at = self.changes.iter().position(changed)?;
        Some((self.rests[at + 1], at + 1 == self.changes.len()))
    }
}

/// What the role of each node can have been, by node.
type Roles<'a> = BTreeMap<&'a str, May>;

/// A listener's node. None is no listener: none was active, or its node is gone.
type Listener = Option<String>;

/// One Operation, as much of it as the evidence needs.
#[derive(Debug)]
struct Did {
    id: String,
    node: String,
    kind: String,
    input: Value,
    succeeded: bool,
    running: bool,
    span: Span,
    /// The environment's status in the answer of the web node and of the worker.
    environment: [Option<String>; 2],
    /// It is a deploy of a development Instance that gave the container the access of its attachments.
    attached: bool,
    /// How much of it a Hub did that keeps listeners.
    kept: i64,
}

impl Did {
    fn names_instance(&self, id: i64) -> bool {
        self.input["instance_id"] == id
            || self.input["instance_ids"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|named| *named == id))
    }

    fn is_for(&self, role: &str) -> bool {
        self.input["role"] == role
    }

    fn from(&self) -> Option<&str> {
        self.input["from"].as_str()
    }

    /// What it did to the role on `node`. None when it has nothing to do with it.
    fn change(&self, node: &str) -> Option<Change> {
        let here = self.node == node;
        let ended = |yes: May, no: May| if self.succeeded { yes } else { no };
        let unless = |before, from_active, from_inactive, interrupts| Change {
            operation: self.id.clone(),
            span: self.span,
            before,
            from_active,
            from_inactive,
            interrupts,
        };
        match self.kind.as_str() {
            // It is refused while the role is active.
            kind::ROLE_ADD if here && self.is_for(ROLE) => {
                let ends = ended(May::ACTIVE, May::INACTIVE);
                Some(unless(May::INACTIVE, ends, ends, false))
            }
            // The node may refuse a removal before it changed anything.
            kind::ROLE_REMOVE if here && self.is_for(ROLE) => {
                let before = match self.input["previous"].as_str() {
                    Some("active") => May::ACTIVE,
                    Some(_) => May::INACTIVE,
                    None => May::EITHER,
                };
                let kept = ended(May::INACTIVE, May::EITHER);
                Some(unless(before, kept, May::INACTIVE, true))
            }
            kinds::ROLE_RELOCATE if self.is_for(ROLE) && here => {
                let ends = ended(May::ACTIVE, May::EITHER);
                Some(unless(May::INACTIVE, ends, ends, false))
            }
            kinds::ROLE_RELOCATE if self.is_for(ROLE) && self.from() == Some(node) => {
                let ends = ended(May::INACTIVE, May::EITHER);
                Some(unless(May::ACTIVE, ends, May::INACTIVE, true))
            }
            kind::NODE_ADD if here => {
                let roles = self.input["roles"].as_array();
                let named = roles.is_some_and(|roles| roles.iter().any(|role| role == ROLE));
                let ran = named && self.succeeded;
                let (active, inactive) = match ran {
                    true => (May::ACTIVE, May::ACTIVE),
                    false => (May::EITHER, May::INACTIVE),
                };
                Some(unless(May::EITHER, active, inactive, true))
            }
            kind::NODE_REMOVE if here => {
                let kept = ended(May::INACTIVE, May::EITHER);
                Some(unless(May::EITHER, kept, May::INACTIVE, true))
            }
            // A converge brings up a role that is down, and never takes one down.
            kind::NODE_CONVERGE
                if here
                    || self.input["nodes"]
                        .as_array()
                        .is_some_and(|nodes| nodes.iter().any(|named| named == node)) =>
            {
                Some(unless(May::EITHER, May::ACTIVE, May::EITHER, false))
            }
            _ => None,
        }
    }
}

/// An Instance that attaches an app, or whose first attachment failed on the way.
#[derive(Debug)]
struct Attached {
    instance: i64,
    /// The attachment is on record.
    recorded: bool,
    since: DateTime<Utc>,
    node: String,
    worker: Option<String>,
    /// A production Instance without a release on record.
    unreleased: bool,
    production: bool,
    /// What is on record of the web side and of the worker.
    sides: [Known; 2],
}

/// What is on record of the listener of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    /// The last one it had for certain.
    listener: Listener,
    /// It may have another one by now.
    unresolved: bool,
}

/// What the listener of one container can be.
#[derive(Debug, Clone)]
struct Container {
    can: BTreeSet<Listener>,
    /// The last one it had for certain.
    last: Option<Listener>,
    /// `last` is from the release before it. It stays while this one is in doubt, and is none of its own when it comes back.
    inherited: bool,
    /// Nothing tells what it was given at all.
    unknown: bool,
}

impl Container {
    fn with(listener: Listener) -> Self {
        Self {
            can: BTreeSet::from([listener.clone()]),
            last: Some(listener),
            inherited: false,
            unknown: false,
        }
    }

    /// It surely took one of `gave`.
    fn takes(&mut self, gave: BTreeSet<Listener>) {
        if gave.len() == 1 {
            self.last = gave.first().cloned();
            self.inherited = false;
        } else {
            self.last = self.last.take().filter(|last| gave.contains(last));
        }
        self.can = gave;
        self.unknown = false;
    }

    /// It may have taken one of `gave`. Then nothing is certain any more when it has to `forget`.
    fn may_take(&mut self, gave: BTreeSet<Listener>, forget: bool) {
        self.can.extend(gave);
        if forget {
            self.last = None;
        }
    }

    /// The release that serves in place of this one, and surely took one of `gave`.
    fn succeeded_by(&self, gave: BTreeSet<Listener>) -> Self {
        let mut next = self.clone();
        next.inherited = true;
        next.takes(gave);
        next
    }

    /// Either of two. What one of them had for certain is only certain when both had it.
    fn or(&self, other: &Self) -> Self {
        let both = |one: &Self| one.last.clone().filter(|_| !one.inherited);
        Self {
            can: self.can.union(&other.can).cloned().collect(),
            last: both(self).filter(|last| both(other).as_ref() == Some(last)),
            inherited: false,
            unknown: self.unknown || other.unknown,
        }
    }

    /// As it comes back into service.
    fn revived(mut self) -> Self {
        if self.inherited {
            (self.last, self.inherited) = (None, false);
        }
        self
    }

    fn known(self) -> Known {
        let unresolved = self.unknown || self.can.len() > 1;
        let can = &self.can;
        let last = self.last.filter(|last| can.contains(last)).flatten();
        Known {
            listener: if unresolved {
                last
            } else {
                self.can.into_iter().next().flatten()
            },
            unresolved,
        }
    }
}

/// Everything the past choices follow from.
#[derive(Debug)]
struct Evidence {
    /// Each node that had the role, with its name and its role over time.
    listeners: BTreeMap<String, (String, Timeline)>,
    /// The nodes that are still there.
    present: BTreeSet<String>,
    /// Those that hold the role now, in any status.
    holders: BTreeSet<String>,
    /// The newest first.
    did: Vec<Did>,
}

impl Evidence {
    fn roles(&self, span: Span) -> Roles<'_> {
        self.listeners
            .iter()
            .map(|(node, (_, role))| (node.as_str(), role.within(span)))
            .collect()
    }

    /// Every listener that `consumer` can have picked while the roles were `roles`.
    fn picks(&self, consumer: &str, roles: &Roles<'_>) -> BTreeSet<Listener> {
        let listener = |node: &str| self.present.get(node).cloned();
        let own = roles.get(consumer).copied().unwrap_or(May::INACTIVE);
        let mut out = BTreeSet::new();
        if own.active {
            out.insert(listener(consumer));
        }
        if !own.inactive {
            return out;
        }
        let mut by_name: Vec<_> = roles
            .iter()
            .filter(|(node, _)| **node != consumer)
            .collect();
        by_name.sort_by_key(|(node, _)| &self.listeners[**node].0);
        for (node, role) in by_name {
            if role.active {
                out.insert(listener(node));
            }
            if !role.inactive {
                return out;
            }
        }
        out.insert(None);
        out
    }

    /// The node that the web side ran on during each of `ours`, which are the newest first.
    fn web_nodes<'a>(attached: &'a Attached, ours: &[&'a Did]) -> Vec<&'a str> {
        let mut node = attached.node.as_str();
        let mut nodes = Vec::with_capacity(ours.len());
        for did in ours {
            nodes.push(node);
            match did.kind.as_str() {
                kinds::INSTANCE_TRANSFER => node = &did.node,
                // A node's Instances move with their role.
                kinds::ROLE_RELOCATE
                    if (did.is_for("app-dev") || did.is_for("app-prod")) && did.node == node =>
                {
                    node = did.from().unwrap_or(node);
                }
                _ => {}
            }
        }
        nodes
    }

    /// What the container that serves `side` was given last. None when no Operation is left to take in that says anything about
    /// it, unless this is the `first` time.
    fn given(&self, attached: &Attached, side: Side, first: bool) -> Option<Known> {
        if side == Side::Worker && attached.worker.is_none() {
            return None;
        }
        let known = &attached.sides[usize::from(side == Side::Worker)];
        let ours: Vec<&Did> = self
            .did
            .iter()
            .filter(|did| did.names_instance(attached.instance))
            // This Hub goes on with one that it recorded and that still runs, and records what comes of it.
            .filter(|did| !(did.kept == RECORDED && did.running))
            .collect();
        let nodes = Self::web_nodes(attached, &ours);

        // Before its first attachment it had none. A production Instance has no container before its first release.
        let mut live = Container::with(None);
        let mut retained: Option<Container> = None;
        let mut exists = !(attached.production && attached.unreleased);
        // Whether the attachment was on record, as far as the changes say so.
        let mut attachment = false;
        // Without the Operation that attached it, nothing says when it got the one it has, only that it was attached since.
        let attaches = |did: &&Did| {
            did.kind == attach::kind::WEBSOCKET_ADD
                && did.succeeded
                && did.span.0 <= attached.since
                && attached.since <= did.span.1
        };
        let mut untold = attached.recorded && !ours.iter().any(attaches);
        let since = (attached.since, DateTime::<Utc>::MAX_UTC);
        let (mut news, mut on_record) = (first, first);

        for (did, web) in ours.iter().zip(&nodes).rev() {
            let consumer = match (side, &attached.worker) {
                (Side::Worker, Some(worker)) => worker.as_str(),
                _ => web,
            };
            if untold && did.span.0 > attached.since {
                untold = false;
                if exists {
                    live.takes(self.picks(consumer, &self.roles(since)));
                }
            }
            attachment |= attached.recorded && did.span.1 >= attached.since;
            // Everything before the first change that is not taken in yet is in what is on record. That says nothing of a retained
            // release, which only the changes tell.
            if did.kept < KEPT && !on_record {
                on_record = true;
                live = Container {
                    unknown: known.unresolved,
                    ..Container::with(known.listener.clone())
                };
            }
            let gives = |attachment: bool| {
                if attachment {
                    self.picks(consumer, &self.roles(did.span))
                } else {
                    BTreeSet::from([None])
                }
            };
            // The outcome of a change that is on record already is only looked at for what a release took with it. An uncertain one
            // leaves nothing certain there.
            let past = did.kept >= KEPT;
            let mut relevant = true;
            match did.kind.as_str() {
                attach::kind::WEBSOCKET_REMOVE => {
                    let gave = BTreeSet::from([None]);
                    if did.succeeded {
                        attachment = attached.recorded && did.span.0 > attached.since;
                        live.takes(gave);
                    } else {
                        live.may_take(gave, past);
                    }
                }
                attach::kind::WEBSOCKET_ADD
                | attach::kind::DATABASE_ADD
                | attach::kind::DATABASE_REMOVE
                | kinds::NODE_SERVICE_ATTACH
                | kinds::NODE_SERVICE_DETACH => {
                    let adds = did.kind == attach::kind::WEBSOCKET_ADD;
                    let gave = gives(attachment || adds);
                    attachment |= adds && did.succeeded;
                    let environment = &did.environment[usize::from(side == Side::Worker)];
                    // No release served yet, so no container took it.
                    if !exists || environment.as_deref() == Some("deferred") {
                        relevant = false;
                    } else if did.succeeded {
                        live.takes(gave);
                    } else {
                        live.may_take(gave, past);
                    }
                }
                // Without an attachment on record it carries no access, and the container keeps what it has.
                kinds::instances::DEPLOY
                    if !attached.production && !attachment && !did.attached =>
                {
                    relevant = false;
                }
                // The same container goes on.
                kinds::instances::DEPLOY if !attached.production => {
                    if did.succeeded {
                        live.takes(gives(attachment));
                    } else {
                        live.may_take(gives(attachment), past);
                    }
                }
                kinds::instances::DEPLOY => {
                    let next = live.succeeded_by(gives(attachment));
                    let before = exists.then(|| live.clone());
                    exists = true;
                    if did.succeeded {
                        (live, retained) = (next, before);
                    } else {
                        // It can have switched before it failed.
                        retained = match (retained, before) {
                            (Some(former), Some(before)) => Some(former.or(&before)),
                            (_, before) => before,
                        };
                        live.may_take(next.can, past);
                    }
                }
                kinds::INSTANCE_ROLLBACK if side == Side::Web => {
                    if did.succeeded {
                        live.takes(gives(attachment));
                    } else {
                        live.may_take(gives(attachment), past);
                    }
                }
                kinds::INSTANCE_ROLLBACK => {
                    // The retained worker comes back with what it was given itself.
                    let mut woken = match retained.take() {
                        Some(retained) => retained.revived(),
                        None => Container {
                            last: None,
                            unknown: true,
                            ..live.clone()
                        },
                    };
                    // This release gives it the access of today then, which can fail.
                    if ![0, TAKEN_IN].contains(&did.kept) {
                        woken.may_take(gives(attachment), true);
                    }
                    if did.succeeded {
                        retained = Some(std::mem::replace(&mut live, woken));
                    } else {
                        let either = live.or(&woken);
                        live.may_take(woken.can, past);
                        live.unknown |= woken.unknown;
                        retained = Some(either);
                    }
                }
                kinds::INSTANCE_TRANSFER if side == Side::Web => {
                    if did.succeeded {
                        live.takes(gives(attachment));
                    } else {
                        live.may_take(gives(attachment), past);
                    }
                }
                // The worker stays, and keeps no release to go back to.
                kinds::INSTANCE_TRANSFER => {
                    relevant = false;
                    if did.succeeded {
                        retained = None;
                    }
                }
                // It moves only what is attached.
                kinds::ROLE_RELOCATE if did.is_for(ROLE) => {
                    match self.relocated(side, (web, consumer), did) {
                        Some((gave, true)) if attachment => live.takes(gave),
                        Some((gave, false)) if attachment => live.may_take(gave, past),
                        _ => relevant = false,
                    }
                }
                // A node's Instances that move with their role.
                kinds::ROLE_RELOCATE if side == Side::Web && !did.is_for("database") => {
                    if did.succeeded {
                        live.takes(gives(attachment));
                    } else {
                        live.may_take(gives(attachment), past);
                    }
                }
                // Not every Instance they name is certain to have taken its access again.
                kinds::ROLE_RELOCATE | kinds::databases::SERVER_TRANSFER => {
                    live.may_take(gives(attachment), past);
                }
                kinds::WEBSOCKET_APP_ROTATE if attached.production => {
                    live.may_take(gives(attachment), past);
                }
                _ => relevant = false,
            }
            news |= relevant && did.kept < KEPT;
        }
        if untold && exists && first {
            let consumer = match (side, &attached.worker) {
                (Side::Worker, Some(worker)) => worker.as_str(),
                _ => attached.node.as_str(),
            };
            live.takes(self.picks(consumer, &self.roles(since)));
        }
        news.then(|| live.known())
    }

    /// What a relocation of the listener itself gave `side`, and whether it surely did. An earlier release moved only the web side of
    /// a split Instance to the new listener: the worker picked again among those active before the switch. None when the
    /// Instance did not use the listener that moved.
    fn relocated(
        &self,
        side: Side,
        (web_node, consumer): (&str, &str),
        did: &Did,
    ) -> Option<(BTreeSet<Listener>, bool)> {
        let (from, to) = (did.from()?, did.node.as_str());
        let mut before = self.roles(did.span);
        before.insert(from, May::ACTIVE);
        before.insert(to, May::INACTIVE);
        let mut next = before.clone();
        next.insert(from, May::INACTIVE);
        next.insert(to, May::ACTIVE);
        // The roles are looked up by name, so both have to be known.
        if !self.listeners.contains_key(from) || !self.listeners.contains_key(to) {
            return Some((
                BTreeSet::from([None, Some(from.into()), Some(to.into())]),
                false,
            ));
        }
        let moved = self.present.get(from).cloned();
        let web = self.picks(web_node, &before);
        let kept = self.picks(consumer, &before);
        // This release looks at both sides, and moves both when either used it.
        let by_both = ![0, TAKEN_IN].contains(&did.kept);
        if !(web.contains(&moved) || by_both && kept.contains(&moved)) {
            return None;
        }
        // This release moves the worker too. Begun by one and ended by the other, it can have done either.
        if ![0, KEPT, TAKEN_IN].contains(&did.kept) {
            let given = self.picks(consumer, &next);
            return Some((kept.into_iter().chain(given).collect(), false));
        }
        let given = match side {
            Side::Worker if did.kept != KEPT => kept.clone(),
            _ => self.picks(consumer, &next),
        };
        let (after, last) = self.listeners[to].1.after(&did.id)?;
        if after == May::ACTIVE && web.len() == 1 && (kept.len() == 1 || !by_both) {
            return Some((given, true));
        }
        // A clean rollback gives every Instance its former listener again, and leaves no role on the target.
        let undone = after == May::INACTIVE && last && !self.holders.contains(to);
        let given = if undone { BTreeSet::new() } else { given };
        Some((kept.into_iter().chain(given).collect(), false))
    }
}

fn span(row: &Row, started: usize, finished: usize) -> Result<Span> {
    let time = |at: usize| -> Result<Option<DateTime<Utc>>> {
        let stored = row.try_get::<Option<String>>(at)?;
        Ok(stored.and_then(|stored| super::parse_time(&stored).ok()))
    };
    // One that still runs, or whose times do not read, can have done its work at any time from there.
    Ok((
        time(started)?.unwrap_or(DateTime::<Utc>::MIN_UTC),
        time(finished)?.unwrap_or(DateTime::<Utc>::MAX_UTC),
    ))
}

async fn attached(tx: &mut Transaction<'_>) -> Result<Vec<Attached>> {
    tx.query(
        "SELECT i.id, t.instance_id IS NOT NULL, t.created_at, i.node, i.worker_node, i.kind = 'production', i.release_live IS NULL,
                COALESCE(t.listener_node, (SELECT listener_node FROM websocket_unattached_listeners WHERE instance_id = i.id AND side = 'web')),
                COALESCE(t.worker_listener_node, (SELECT listener_node FROM websocket_unattached_listeners WHERE instance_id = i.id AND side = 'worker')),
                EXISTS (SELECT 1 FROM websocket_unresolved_listeners WHERE instance_id = i.id AND side = 'web'),
                EXISTS (SELECT 1 FROM websocket_unresolved_listeners WHERE instance_id = i.id AND side = 'worker')
         FROM instances i LEFT JOIN websocket_app_targets t ON t.instance_id = i.id
         WHERE t.instance_id IS NOT NULL
            OR i.id IN (SELECT instance_id FROM websocket_unattached_listeners)
            OR i.id IN (SELECT instance_id FROM websocket_unresolved_listeners)
            OR EXISTS (
             SELECT 1 FROM operations o WHERE o.kind = 'instance.websocket_add' AND o.status NOT IN ('succeeded', 'queued')
                 AND json_valid(o.params) AND json_extract(o.params, '$.instance_id') = i.id)
         ORDER BY i.id",
    )
    .select()
    .await?
    .iter()
    .map(|row| {
        let production = row.try_get::<i64>(5)? != 0;
        let side = |listener, unresolved| -> Result<Known> {
            Ok(Known {
                listener: row.try_get(listener)?,
                unresolved: row.try_get::<i64>(unresolved)? != 0,
            })
        };
        let since = row.try_get::<Option<String>>(2)?;
        let since = since.and_then(|since| super::parse_time(&since).ok());
        Ok(Attached {
            instance: row.try_get(0)?,
            recorded: row.try_get::<i64>(1)? != 0,
            since: since.unwrap_or(DateTime::<Utc>::MIN_UTC),
            node: row.try_get(3)?,
            worker: row.try_get(4)?,
            unreleased: production && row.try_get::<i64>(6)? != 0,
            production,
            sides: [side(7, 9)?, side(8, 10)?],
        })
    })
    .collect()
}

async fn evidence(tx: &mut Transaction<'_>) -> Result<Evidence> {
    let rows = tx
        .query(
            "SELECT id, node, kind, params, status, created_at, finished_at,
                    CASE WHEN json_valid(result) THEN json_extract(result, '$.node.environment.status') END,
                    CASE WHEN json_valid(result) THEN json_extract(result, '$.worker.environment.status') END,
                    CASE WHEN json_valid(result) THEN json_extract(result, '$.phases.attach.state') = 'done' END,
                    listeners_kept
             FROM operations
             WHERE status <> 'queued' AND json_valid(params) AND (
                 kind IN ('node.add', 'node.remove', 'node.role_add', 'node.role_remove', 'node.role_relocate', 'node.converge')
                 OR (kind LIKE 'instance.%' OR kind IN ('websocket.app_rotate', 'database_server.transfer'))
                    AND (json_type(params, '$.instance_ids') = 'array' OR json_extract(params, '$.instance_id') IN (
                         SELECT instance_id FROM websocket_app_targets
                         UNION SELECT instance_id FROM websocket_unattached_listeners
                         UNION SELECT instance_id FROM websocket_unresolved_listeners
                         UNION SELECT json_extract(a.params, '$.instance_id') FROM operations a
                         WHERE a.kind = 'instance.websocket_add' AND json_valid(a.params))))
             ORDER BY julianday(created_at) DESC, rowid DESC",
        )
        .select()
        .await?;
    let mut did = Vec::with_capacity(rows.len());
    for row in &rows {
        did.push(Did {
            id: row.try_get(0)?,
            node: row.try_get(1)?,
            kind: row.try_get(2)?,
            input: super::json(row, 3)?,
            succeeded: row.try_get::<String>(4)? == "succeeded",
            running: row.try_get::<String>(4)? == "running",
            span: span(row, 5, 6)?,
            environment: [row.try_get(7)?, row.try_get(8)?],
            attached: row.try_get::<Option<i64>>(9)? == Some(1),
            kept: row.try_get(10)?,
        });
    }
    let mut names = BTreeMap::new();
    let mut present = BTreeSet::new();
    for row in tx
        .query("SELECT id, name, id IN (SELECT id FROM nodes) FROM node_names")
        .select()
        .await?
    {
        let (id, name): (String, String) = (row.try_get(0)?, row.try_get(1)?);
        if row.try_get::<i64>(2)? != 0 {
            present.insert(id.clone());
        }
        names.insert(id, name);
    }
    // The role on record now: whether it is a listener Instances pick, and since when.
    let mut now = BTreeMap::new();
    for row in tx
        .query(
            "SELECT r.node, r.status = 'active', r.created_at, EXISTS (SELECT 1 FROM websocket_nodes w WHERE w.node = r.node)
             FROM node_roles r WHERE r.role = 'websocket'",
        )
        .select()
        .await?
    {
        let since = super::parse_time(&row.try_get::<String>(2)?).ok();
        let role = (row.try_get::<i64>(1)? != 0, row.try_get::<i64>(3)? != 0, since);
        now.insert(row.try_get::<String>(0)?, role);
    }
    let named = |did: &Did| {
        let listed = did.input["roles"].as_array();
        did.is_for(ROLE) || listed.is_some_and(|roles| roles.iter().any(|role| role == ROLE))
    };
    let mut held: BTreeSet<&str> = now.keys().map(String::as_str).collect();
    for did in did
        .iter()
        .filter(|did| did.kind != kind::NODE_CONVERGE && named(did))
    {
        held.insert(&did.node);
        held.extend(did.from());
    }
    let listeners = held
        .into_iter()
        .map(|node| {
            let mut changes: Vec<_> = did
                .iter()
                .rev()
                .filter_map(|did| did.change(node))
                .collect();
            let recorded = now.get(node);
            // A role that is down says by its Operations how it came to be. Without one, it can have been active until now.
            let told = |change: &Change| change.before != May::EITHER || change.interrupts;
            let untold = !changes.iter().any(told);
            if let Some((.., Some(since))) = recorded {
                begin(&mut changes, *since);
            }
            let status = match recorded {
                Some((true, true, _)) => May::ACTIVE,
                // Active, and no listener on record for anyone to pick.
                Some((true, false, _)) => May::EITHER,
                Some(_) if untold => May::EITHER,
                _ => May::INACTIVE,
            };
            let name = names.get(node).cloned().unwrap_or_else(|| node.to_owned());
            (node.to_owned(), (name, Timeline::new(changes, status)))
        })
        .collect();
    Ok(Evidence {
        listeners,
        present,
        holders: now.into_keys().collect(),
        did,
    })
}

/// Adds that the role came on record at `since`, unless one of its `changes` was under way then: that one says how.
fn begin(changes: &mut Vec<Change>, since: DateTime<Utc>) {
    if changes
        .iter()
        .any(|c| c.span.0 <= since && since <= c.span.1)
    {
        return;
    }
    let at = changes.partition_point(|change| change.span.0 < since);
    changes.insert(
        at,
        Change {
            operation: String::new(),
            span: (since, since),
            before: May::INACTIVE,
            from_active: May::EITHER,
            from_inactive: May::EITHER,
            interrupts: false,
        },
    );
}

/// Records the listener each side of every Instance was given by what is not taken in yet, or that nothing on record tells which.
/// A side that a failed first attachment may have left with one is unresolved too. The `first` time there is nothing on record
/// to go by.
pub(super) async fn recover(tx: &mut Transaction<'_>, first: bool) -> Result<()> {
    let attached = attached(tx).await?;
    if attached.is_empty() {
        return Ok(());
    }
    let evidence = evidence(tx).await?;
    for instance in &attached {
        for side in [Side::Web, Side::Worker] {
            if let Some(known) = evidence.given(instance, side, first) {
                record(tx, instance.instance, side, &known).await?;
            }
        }
    }
    Ok(())
}

async fn record(tx: &mut Transaction<'_>, id: i64, side: Side, known: &Known) -> Result<()> {
    let update = match side {
        Side::Web => "UPDATE websocket_app_targets SET listener_node = ?2 WHERE instance_id = ?1",
        Side::Worker => {
            "UPDATE websocket_app_targets SET worker_listener_node = ?2 WHERE instance_id = ?1"
        }
    };
    let attached = tx
        .query(update)
        .bind(id)
        .bind(&known.listener)
        .update()
        .await?;
    let unattached =
        "DELETE FROM websocket_unattached_listeners WHERE instance_id = ?1 AND side = ?2";
    tx.query(unattached)
        .bind(id)
        .bind(side.as_str())
        .delete()
        .await?;
    if let Some(listener) = known.listener.as_ref().filter(|_| attached == 0) {
        tx.query("INSERT INTO websocket_unattached_listeners (instance_id, side, listener_node) VALUES (?1, ?2, ?3)")
            .bind(id)
            .bind(side.as_str())
            .bind(listener)
            .statement()
            .await?;
    }
    // One that was unresolved already keeps the Operation that raised the doubt.
    let mark = if known.unresolved {
        "INSERT INTO websocket_unresolved_listeners (instance_id, side) VALUES (?1, ?2) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM websocket_unresolved_listeners WHERE instance_id = ?1 AND side = ?2"
    };
    tx.query(mark)
        .bind(id)
        .bind(side.as_str())
        .statement()
        .await?;
    Ok(())
}
