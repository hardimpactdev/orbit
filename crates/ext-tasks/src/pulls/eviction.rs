//! How often one of Orbit's own pull requests enters the merge queue of `main` again after GitHub evicted it for a merge
//! conflict (`task/publish-and-merge`): once per head and tip of `main`.
//!
//! GitHub evicts clean work too, when it was tested on top of a predecessor that failed, and can keep answering that a
//! conflicting head is mergeable. Only the queue's own validation tells the two apart, so an evicted head gets one more
//! entry on each tip, and a second eviction holds that pair. What decides is kept apart from the last dequeue in
//! [`state`], which every accepted queue request clears.
//!
//! [`read`] takes the pull request's membership, head, queue events and the tip from one GitHub answer. The order of the
//! events decides, never a time. Which head a removal took out comes first ([`History::place`]) and is kept. What that means
//! for the live head ([`History::exit`]) is another question, and whether it may enter again a third. What nothing places or
//! explains holds the head: Orbit never enters it to find out.

use std::collections::BTreeMap;

use chrono::{SecondsFormat, Utc};
use laravel::db::{Query, default_connection};
use orbit_extension::{HostResult, Refusal};
use orbit_proto::instance_check::Commit;
use serde_json::json;

use super::{Error, github_error, state};
use crate::github::{QUEUE_EVENTS, QueueChange, QueueEvent, QueueTarget};

/// GitHub's reason for a pull request it could not merge onto the group before it.
const CONFLICT: &str = "MERGE_CONFLICT";
/// The `reason` in the details of a [`spent`] refusal.
const SPENT: &str = "conflict_reentry_spent";

/// What GitHub shows of a pull request at one head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Entry {
    Queued,
    /// It is not queued and nothing about how it left keeps it out.
    Open(Ticket),
}

/// Leave for one queue request, which [`Ticket::claim`] records before GitHub is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Ticket {
    /// The tip of `main` whose one re-entry this is, for a head evicted for a merge conflict. An ordinary entry has none.
    again: Option<Commit>,
    /// The newest queue event before the request.
    seen: Option<String>,
}

/// The head Orbit last queued, or saw queued.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    head: String,
    /// The newest queue event before it entered, or its own entry.
    seen: Option<String>,
    /// Whether GitHub accepted the request or showed the head queued. An unconfirmed one may never have entered.
    confirmed: bool,
}

/// GitHub's last `dequeued` delivery that named a head.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dequeue {
    head: String,
    reason: Option<String>,
    /// Whether its removal was found among the queue events.
    placed: bool,
    recorded_at: String,
}

/// What is known of one removal GitHub showed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Removal {
    /// The head it took out, once something says so. A commit GitHub names can also be one Orbit does not know.
    head: Option<String>,
    /// The head that was live when Orbit first saw the removal.
    first_head: String,
    /// Whether a delivery told of it.
    delivered: bool,
}

/// Everything that says which heads were in the queue and how they left, for the live `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct History {
    head: String,
    member: Option<Member>,
    dequeues: Vec<Dequeue>,
    /// The synthetic commits of the pull request's destroyed merge groups.
    groups: Vec<String>,
    /// By the ID of the removal's event.
    removals: BTreeMap<String, Removal>,
}

/// How the live head last left the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// It did not, or how it left no longer matters.
    None,
    /// It may have, and nothing says whether or why.
    Unknown,
    /// GitHub's reason, as its `dequeued` delivery spells it.
    Left(&'static str),
}

/// GitHub's known removal reasons in the spelling of its `dequeued` delivery. The timeline may use another case, and names
/// red checks its own way. Anything else, `UNKNOWN_REMOVAL_REASON` too, says nothing.
fn known(reason: Option<&str>) -> Option<&'static str> {
    const REASONS: [(&str, &str); 14] = [
        (CONFLICT, CONFLICT),
        (state::MANUAL, state::MANUAL),
        ("CI_FAILURE", "CI_FAILURE"),
        ("FAILED_CHECKS", "CI_FAILURE"),
        ("CI_TIMEOUT", "CI_TIMEOUT"),
        ("CHECKS_TIMED_OUT", "CI_TIMEOUT"),
        ("MERGE", "MERGE"),
        ("MERGED", "MERGE"),
        ("ALREADY_MERGED", "ALREADY_MERGED"),
        ("QUEUE_CLEARED", "QUEUE_CLEARED"),
        ("ROLL_BACK", "ROLL_BACK"),
        ("BRANCH_PROTECTIONS", "BRANCH_PROTECTIONS"),
        ("GIT_TREE_INVALID", "GIT_TREE_INVALID"),
        ("INVALID_MERGE_COMMIT", "INVALID_MERGE_COMMIT"),
    ];
    let reason = reason?.trim();
    REASONS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(reason))
        .map(|&(_, known)| known)
}

/// The reason of a removal, `None` for another event.
fn removal(event: &QueueEvent) -> Option<(Option<&'static str>, Option<&str>)> {
    match &event.change {
        QueueChange::Removed { reason, head } => Some((known(reason.as_deref()), head.as_deref())),
        QueueChange::Added | QueueChange::Reopened => None,
    }
}

/// Whether GitHub shows one removal and no older one can have left the bounded window.
fn sole_removal(events: &[QueueEvent]) -> bool {
    let removals = events.iter().filter(|event| removal(event).is_some());
    removals.count() == 1 && events.len() < QUEUE_EVENTS
}

impl Member {
    /// The queue events after this membership began. An event past the bounded window is older than everything in it.
    fn since<'a>(&self, events: &'a [QueueEvent]) -> &'a [QueueEvent] {
        let seen = events
            .iter()
            .position(|event| Some(&event.id) == self.seen.as_ref());
        &events[seen.map_or(0, |at| at + 1)..]
    }
}

impl Dequeue {
    /// Whether it can tell of a removal with GitHub's `reason`.
    fn fits(&self, reason: Option<&'static str>) -> bool {
        match (known(self.reason.as_deref()), reason) {
            (Some(told), Some(shown)) => told == shown,
            _ => true,
        }
    }
}

impl History {
    /// Whether Orbit knows `head` as one of the pull request's. GitHub may also name a merge group's commit.
    fn knows(&self, head: &str) -> bool {
        self.head == head
            || self
                .member
                .as_ref()
                .is_some_and(|member| member.head == head)
            || self.dequeues.iter().any(|dequeue| dequeue.head == head)
    }

    /// [`removal`], where a known merge group's commit names no head.
    fn removal<'a>(
        &self,
        event: &'a QueueEvent,
    ) -> Option<(Option<&'static str>, Option<&'a str>)> {
        let (reason, named) = removal(event)?;
        let named = named.filter(|named| !self.groups.iter().any(|group| group == named));
        Some((reason, named))
    }

    /// The delivery that named the live head and whose removal GitHub does not show yet, or nothing places.
    fn waiting(&self) -> Option<&Dequeue> {
        self.dequeues
            .iter()
            .find(|dequeue| !dequeue.placed && dequeue.head == self.head)
    }

    /// Finds the head each removal took out, from the strongest evidence to the weakest. A placed one stays.
    fn place(&mut self, events: &[QueueEvent]) {
        let shown: Vec<_> = events
            .iter()
            .filter_map(|event| Some((event.id.as_str(), self.removal(event)?)))
            .collect();
        // Placed before the group's delivery came: its commit is no head.
        for removal in self.removals.values_mut() {
            removal
                .head
                .take_if(|head| self.groups.iter().any(|group| group == head));
        }
        for &(id, (_, named)) in &shown {
            let known = named.filter(|named| self.knows(named)).map(str::to_owned);
            let first_head = self.head.clone();
            let removal = self.removals.entry(id.to_owned()).or_insert(Removal {
                head: None,
                first_head,
                delivered: false,
            });
            if removal.head.is_none() {
                removal.head = known;
            }
        }
        // A head that was in the queue left with the first removal after it entered.
        if let Some(member) = &self.member {
            let since = member.since(events);
            if (member.confirmed || (member.head == self.head && !since.is_empty()))
                && let Some(ended) = since.iter().find(|event| removal(event).is_some())
                && let Some(removal) = self.removals.get_mut(&ended.id)
            {
                removal.head.get_or_insert_with(|| member.head.clone());
            }
        }
        for &(id, (_, named)) in &shown {
            if let (Some(named), Some(removal)) = (named, self.removals.get_mut(id)) {
                removal.head.get_or_insert_with(|| named.to_owned());
            }
        }
        // A delivery tells of the first removal of its head that none told of and that has no other reason. When GitHub gives
        // that one no reason, only a sole removal is sure to be the one a delivery with a reason means.
        let sole = sole_removal(events);
        for dequeue in self.dequeues.iter_mut().filter(|dequeue| !dequeue.placed) {
            let explains = known(dequeue.reason.as_deref()).is_some();
            let told = shown.iter().find(|(id, (reason, _))| {
                dequeue.fits(*reason)
                    && (sole || !explains || reason.is_some())
                    && self.removals.get(*id).is_some_and(|removal| {
                        !removal.delivered && removal.head.as_ref() == Some(&dequeue.head)
                    })
            });
            if let Some(removal) = told.and_then(|(id, _)| self.removals.get_mut(*id)) {
                removal.delivered = true;
                dequeue.placed = true;
            }
        }
        self.place_newest(events);
    }

    /// Places the newest removal by a delivery alone, when that can mean no other removal and no other delivery can mean
    /// this one.
    fn place_newest(&mut self, events: &[QueueEvent]) {
        let open = |id: &str| self.removals.get(id).is_some_and(|r| r.head.is_none());
        let Some((id, (reason, _))) = events
            .last()
            .and_then(|event| Some((event.id.clone(), removal(event)?)))
            .filter(|(id, _)| open(id))
        else {
            return;
        };
        let unplaced = events
            .iter()
            .filter(|event| removal(event).is_some() && open(&event.id))
            .count();
        // Of another head whose removal is known, a further delivery is a repeated one
        // when an already-placed removal of that head could have the delivery's reason
        // (or aged out of the bounded window, so its reason is no longer visible).
        let settled = |dequeue: &Dequeue| {
            dequeue.head != self.head
                && self.removals.iter().any(|(event_id, removal)| {
                    removal.head.as_ref() == Some(&dequeue.head)
                        && events
                            .iter()
                            .find(|event| event.id == *event_id)
                            .and_then(|event| self.removal(event))
                            .is_none_or(|(shown_reason, _)| dequeue.fits(shown_reason))
                })
        };
        let telling: Vec<_> = (0..self.dequeues.len())
            .filter(|&at| !self.dequeues[at].placed && !settled(&self.dequeues[at]))
            .collect();
        let own = telling
            .iter()
            .copied()
            .find(|&at| self.dequeues[at].head == self.head);
        let first_seen_here = self.removals[&id].first_head == self.head;
        let fits_one_open = |at: usize| {
            events
                .iter()
                .filter(|event| {
                    open(&event.id)
                        && removal(event)
                            .is_some_and(|(shown_reason, _)| self.dequeues[at].fits(shown_reason))
                })
                .count()
                == 1
        };
        let at = match (own, telling.as_slice()) {
            // The live head's entry is the newest one: each other delivery needs an older removal.
            (Some(own), all) if first_seen_here && all.len() <= unplaced => own,
            // Another head's delivery may also mean a removal at a commit Orbit does not know.
            (None, &[other]) if fits_one_open(other) && !self.meets_unknown(events, other) => other,
            _ => return,
        };
        if !self.dequeues[at].fits(reason) {
            return;
        }
        self.dequeues[at].placed = true;
        let head = self.dequeues[at].head.clone();
        if let Some(removal) = self.removals.get_mut(&id) {
            removal.head = Some(head);
            removal.delivered = true;
        }
    }

    /// Whether the delivery at `at` can mean a removal for which GitHub names a commit Orbit does not know.
    fn meets_unknown(&self, events: &[QueueEvent], at: usize) -> bool {
        events.iter().any(|event| {
            self.removal(event).is_some_and(|(reason, named)| {
                named.is_some_and(|named| !self.knows(named))
                    && self.dequeues[at].fits(reason)
                    // A known membership may have placed it all the same.
                    && self
                        .removals
                        .get(&event.id)
                        .and_then(|removal| removal.head.as_deref())
                        .is_none_or(|head| !self.knows(head))
            })
        })
    }

    /// How the live head last left the queue, once [`Self::place`] ran.
    fn exit(&self, events: &[QueueEvent]) -> Exit {
        let own = self.member.as_ref().filter(|m| m.head == self.head);
        let entered = own.is_some_and(|member| member.confirmed);
        let quiet = own.is_some_and(|member| member.since(events).is_empty());
        let waits = self.waiting().is_some();
        let Some(last) = events.last() else {
            return if entered || waits {
                Exit::Unknown
            } else {
                Exit::None
            };
        };
        let (reason, _) = match (&last.change, removal(last)) {
            (_, Some(removal)) => removal,
            (QueueChange::Added, _) => {
                // Someone entered and is gone, and GitHub does not show it yet. Only another head's own entry is no matter.
                let others = self.member.as_ref().is_some_and(|member| {
                    member.head != self.head
                        && member.confirmed
                        && member.since(events).iter().all(|e| removal(e).is_none())
                });
                return if others && !waits {
                    Exit::None
                } else {
                    Exit::Unknown
                };
            }
            // Closing it took it out of the queue, whatever happened before.
            _ => return Exit::None,
        };
        if entered && quiet {
            // The newest removal is older than this entry.
            return Exit::Unknown;
        }
        let Some(removal) = self.removals.get(&last.id) else {
            return Exit::Unknown;
        };
        match removal.head.as_deref() {
            Some(head) if head == self.head => match reason.or_else(|| self.told_reason(events)) {
                Some(reason) => Exit::Left(reason),
                None => Exit::Unknown,
            },
            _ if waits => Exit::Unknown,
            Some(_) => Exit::None,
            None => {
                let harmless =
                    reason.is_some_and(|reason| reason != CONFLICT && !state::holds(reason));
                if harmless || removal.first_head != self.head {
                    Exit::None
                } else {
                    Exit::Unknown
                }
            }
        }
    }

    /// The reason a delivery gave for the live head, when GitHub shows only the one removal it can mean. A commit Orbit does
    /// not know may be this head's merge group, so no other removal is ever left out.
    fn told_reason(&self, events: &[QueueEvent]) -> Option<&'static str> {
        let dequeue = self.dequeues.iter().find(|d| d.head == self.head)?;
        known(dequeue.reason.as_deref()).filter(|_| sole_removal(events))
    }

    /// Whether GitHub shows a conflict removal of the live head.
    fn conflicted(&self, events: &[QueueEvent]) -> bool {
        events.iter().any(|event| {
            removal(event).is_some_and(|(reason, _)| reason == Some(CONFLICT))
                && self
                    .removals
                    .get(&event.id)
                    .is_some_and(|removal| removal.head.as_ref() == Some(&self.head))
        })
    }
}

/// Records what `live` shows of past removals while `head` is held outside the queue, without
/// updating queue membership or refusing.
pub(super) async fn observe(
    project: i64,
    number: u64,
    head: &Commit,
    live: &QueueTarget,
) -> HostResult<()> {
    let pull = id(number)?;
    let recorded = history(project, pull, head).await?;
    let mut history = recorded.clone();
    history.place(&live.events);
    keep(project, pull, &recorded, &history).await
}

/// Decides what `live` means for pull request `number` at `head`, and records what it shows of how the head left.
///
/// # Errors
///
/// Refuses while a manual dequeue, red CI, an unexplained removal or a spent re-entry keeps the head out.
pub(super) async fn read(
    project: i64,
    number: u64,
    head: &Commit,
    live: &QueueTarget,
) -> HostResult<Entry> {
    let pull = id(number)?;
    let events = &live.events;
    let newest = events.last().map(|event| event.id.clone());
    let recorded = history(project, pull, head).await?;
    let mut history = recorded.clone();
    history.place(events);
    keep(project, pull, &recorded, &history).await?;
    if live.queued {
        let added = events
            .iter()
            .rev()
            .find(|event| event.change == QueueChange::Added)
            .map(|event| event.id.clone());
        // Until GitHub shows this entry, what was newest before the request stays the mark.
        let seen = match history.member {
            Some(member)
                if member.head == head.as_str() && (added.is_none() || added != newest) =>
            {
                member.seen
            }
            _ => added,
        };
        remember(project, pull, head, seen, Asked::Entered).await?;
        return Ok(Entry::Queued);
    }
    let recorded = state::read(project, number).await?;
    let exit = history.exit(events);
    let mut evicted = evicted(project, pull, head).await?;
    if !evicted && (exit == Exit::Left(CONFLICT) || history.conflicted(events)) {
        record(project, number, head).await?;
        evicted = true;
    }
    if let Some(hold) = recorded.settled_hold(head) {
        return Err(hold);
    }
    if let Exit::Left(reason) = exit {
        // What the lost, late or still missing delivery would have recorded.
        let noted = recorded.reason_for(head);
        if noted != Some(reason) && (noted.is_some() || state::holds(reason)) {
            state::record_dequeue(project, number, head, Some(reason)).await?;
        }
        if let Some(hold) = state::read(project, number).await?.settled_hold(head) {
            return Err(hold);
        }
    }
    let again = if evicted {
        let tip = live
            .default_tip
            .as_deref()
            .and_then(Commit::parse)
            .ok_or_else(|| github_error(Error::Response))?;
        if reentered(project, pull, head, &tip).await? {
            return Err(spent(head, &tip));
        }
        Some(tip)
    } else {
        None
    };
    if exit == Exit::Unknown {
        return Err(state::dequeue_pending(head));
    }
    Ok(Entry::Open(Ticket {
        again,
        seen: newest,
    }))
}

impl Ticket {
    /// Records the queue request for `head` before GitHub is asked, and spends the re-entry it needs. Whatever becomes of
    /// the request, that pair never gets another one.
    ///
    /// # Errors
    ///
    /// Refuses when another pass spent the re-entry first.
    pub(super) async fn claim(self, project: i64, number: u64, head: &Commit) -> HostResult<()> {
        let pull = id(number)?;
        if let Some(tip) = &self.again {
            let claimed = sql("INSERT OR IGNORE INTO task_conflict_reentries
                    (project_id, pull_request, head_sha, base_sha, spent_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)")?
            .bind(project)
            .bind(pull)
            .bind(head.as_str())
            .bind(tip.as_str())
            .bind(now())
            .update()
            .await
            .map_err(error)?
                > 0;
            if !claimed {
                return Err(spent(head, tip));
            }
        }
        remember(project, pull, head, self.seen, Asked::Unanswered).await
    }
}

/// Records that GitHub accepted the request [`Ticket::claim`] recorded.
pub(super) async fn entered(project: i64, number: u64, head: &Commit) -> HostResult<()> {
    execute(
        sql("UPDATE task_queue_memberships SET confirmed = 1
             WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3")?
        .bind(project)
        .bind(id(number)?)
        .bind(head.as_str()),
    )
    .await
}

/// Records GitHub's `dequeued` delivery that named `head`. A conflict is an eviction of that head at once, unless Orbit last
/// knew another one queued: then [`read`] places it among GitHub's events first.
pub(super) async fn dequeued(
    project: i64,
    number: u64,
    head: &Commit,
    reason: Option<&str>,
) -> HostResult<()> {
    let pull = id(number)?;
    execute(
        sql(
            "INSERT INTO task_queue_dequeues (project_id, pull_request, head_sha, reason, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (project_id, pull_request, head_sha) DO UPDATE SET
                reason = excluded.reason, placed = 0, recorded_at = excluded.recorded_at",
        )?
        .bind(project)
        .bind(pull)
        .bind(head.as_str())
        .bind(reason)
        .bind(now()),
    )
    .await?;
    if known(reason) != Some(CONFLICT) {
        return Ok(());
    }
    match membership(project, pull).await? {
        Some(member) if member.head != head.as_str() => Ok(()),
        _ => record(project, number, head).await,
    }
}

/// Records the synthetic commit of a merge group GitHub destroyed with the pull request in it.
pub(super) async fn group(project: i64, number: u64, group: &Commit) -> HostResult<()> {
    execute(
        sql(
            "INSERT OR IGNORE INTO task_queue_groups (project_id, pull_request, group_sha)
             VALUES (?1, ?2, ?3)",
        )?
        .bind(project)
        .bind(id(number)?)
        .bind(group.as_str()),
    )
    .await
}

/// Records that GitHub evicted `head` for a merge conflict.
async fn record(project: i64, number: u64, head: &Commit) -> HostResult<()> {
    execute(
        sql(
            "INSERT OR IGNORE INTO task_conflict_evictions (project_id, pull_request, head_sha, recorded_at)
             VALUES (?1, ?2, ?3, ?4)",
        )?
        .bind(project)
        .bind(id(number)?)
        .bind(head.as_str())
        .bind(now()),
    )
    .await
}

/// The Project's open pull requests with a recorded conflict eviction.
pub(super) async fn pulls(project: i64) -> HostResult<Vec<u64>> {
    let rows = sql(
        "SELECT DISTINCT e.pull_request FROM task_conflict_evictions e
         LEFT JOIN task_pull_state s ON s.project_id = e.project_id AND s.pull_request = e.pull_request
         WHERE e.project_id = ?1 AND COALESCE(s.open, 1) = 1 ORDER BY e.pull_request",
    )?
    .bind(project)
    .select()
    .await
    .map_err(error)?;
    rows.iter()
        .map(|row| {
            let number = row.try_get::<i64>(0).map_err(error)?;
            u64::try_from(number).map_err(|_| invalid())
        })
        .collect()
}

/// Forgets a pull request that merged.
pub(super) async fn forget(project: i64, number: u64) -> HostResult<()> {
    let pull = id(number)?;
    for statement in [
        "DELETE FROM task_queue_memberships WHERE project_id = ?1 AND pull_request = ?2",
        "DELETE FROM task_queue_dequeues WHERE project_id = ?1 AND pull_request = ?2",
        "DELETE FROM task_queue_removals WHERE project_id = ?1 AND pull_request = ?2",
        "DELETE FROM task_queue_groups WHERE project_id = ?1 AND pull_request = ?2",
        "DELETE FROM task_conflict_evictions WHERE project_id = ?1 AND pull_request = ?2",
        "DELETE FROM task_conflict_reentries WHERE project_id = ?1 AND pull_request = ?2",
    ] {
        execute(sql(statement)?.bind(project).bind(pull)).await?;
    }
    Ok(())
}

/// The refusal of a head whose one re-entry on `tip` was used. The task's conflict refusal points to the round that
/// repairs a conflict once GitHub reports it.
fn spent(head: &Commit, tip: &Commit) -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.conflict",
        format!(
            "GitHub removed head {} from the merge queue for a merge conflict, and its one re-entry on main at {} is spent. A new commit or a newer main decides again; use task:resolve-conflicts if the conflict is real.",
            head.as_str(),
            tip.as_str()
        ),
    )
    .with_details(json!({"reason": SPENT, "head": head.as_str(), "base": tip.as_str()}))
}

/// The head and tip of a [`spent`] refusal.
pub(super) fn spent_pair(refusal: &Refusal) -> Option<(&str, &str)> {
    let details = refusal
        .details
        .as_ref()
        .filter(|details| details["reason"] == SPENT)?;
    Some((details["head"].as_str()?, details["base"].as_str()?))
}

/// Everything recorded about the pull request, for the live `head`.
async fn history(project: i64, pull: i64, head: &Commit) -> HostResult<History> {
    let dequeues = sql(
        "SELECT head_sha, reason, placed, recorded_at FROM task_queue_dequeues
         WHERE project_id = ?1 AND pull_request = ?2 ORDER BY recorded_at, head_sha",
    )?
    .bind(project)
    .bind(pull)
    .select()
    .await
    .map_err(error)?
    .iter()
    .map(|row| {
        Ok(Dequeue {
            head: row.try_get(0).map_err(error)?,
            reason: row.try_get(1).map_err(error)?,
            placed: row.try_get::<i64>(2).map_err(error)? == 1,
            recorded_at: row.try_get(3).map_err(error)?,
        })
    })
    .collect::<HostResult<_>>()?;
    let removals = sql(
        "SELECT event_id, head_sha, first_head_sha, delivered FROM task_queue_removals
         WHERE project_id = ?1 AND pull_request = ?2",
    )?
    .bind(project)
    .bind(pull)
    .select()
    .await
    .map_err(error)?
    .iter()
    .map(|row| {
        let removal = Removal {
            head: row.try_get(1).map_err(error)?,
            first_head: row.try_get(2).map_err(error)?,
            delivered: row.try_get::<i64>(3).map_err(error)? == 1,
        };
        Ok((row.try_get(0).map_err(error)?, removal))
    })
    .collect::<HostResult<_>>()?;
    let groups =
        sql("SELECT group_sha FROM task_queue_groups WHERE project_id = ?1 AND pull_request = ?2")?
            .bind(project)
            .bind(pull)
            .select()
            .await
            .map_err(error)?
            .iter()
            .map(|row| row.try_get(0).map_err(error))
            .collect::<HostResult<_>>()?;
    Ok(History {
        groups,
        head: head.as_str().to_owned(),
        member: membership(project, pull).await?,
        dequeues,
        removals,
    })
}

/// Keeps what [`History::place`] found beyond `before`.
async fn keep(project: i64, pull: i64, before: &History, history: &History) -> HostResult<()> {
    for (event, removal) in &history.removals {
        if before.removals.get(event) == Some(removal) {
            continue;
        }
        execute(
            sql("INSERT INTO task_queue_removals
                    (project_id, pull_request, event_id, head_sha, first_head_sha, delivered)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (project_id, pull_request, event_id) DO UPDATE SET
                    head_sha = excluded.head_sha, delivered = excluded.delivered")?
            .bind(project)
            .bind(pull)
            .bind(event.as_str())
            .bind(removal.head.as_deref())
            .bind(removal.first_head.as_str())
            .bind(i64::from(removal.delivered)),
        )
        .await?;
    }
    for (was, dequeue) in before.dequeues.iter().zip(&history.dequeues) {
        if was.placed == dequeue.placed {
            continue;
        }
        // A delivery that came meanwhile is another one, still to be placed.
        execute(
            sql(
                "UPDATE task_queue_dequeues SET placed = 1
                 WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND recorded_at = ?4",
            )?
            .bind(project)
            .bind(pull)
            .bind(dequeue.head.as_str())
            .bind(dequeue.recorded_at.as_str()),
        )
        .await?;
    }
    Ok(())
}

async fn membership(project: i64, pull: i64) -> HostResult<Option<Member>> {
    sql(
        "SELECT head_sha, seen_event, confirmed FROM task_queue_memberships
         WHERE project_id = ?1 AND pull_request = ?2",
    )?
    .bind(project)
    .bind(pull)
    .select_one()
    .await
    .map_err(error)?
    .map(|row| {
        Ok(Member {
            head: row.try_get(0).map_err(error)?,
            seen: row.try_get(1).map_err(error)?,
            confirmed: row.try_get::<i64>(2).map_err(error)? == 1,
        })
    })
    .transpose()
}

/// How sure a membership is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// Orbit is about to ask, and may never learn the answer.
    Unanswered,
    /// GitHub showed the head queued.
    Entered,
}

async fn remember(
    project: i64,
    pull: i64,
    head: &Commit,
    seen: Option<String>,
    asked: Asked,
) -> HostResult<()> {
    execute(
        sql(
            "INSERT INTO task_queue_memberships
                (project_id, pull_request, head_sha, seen_event, confirmed, recorded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (project_id, pull_request) DO UPDATE SET
                head_sha = excluded.head_sha, seen_event = excluded.seen_event, confirmed = excluded.confirmed,
                recorded_at = excluded.recorded_at",
        )?
        .bind(project)
        .bind(pull)
        .bind(head.as_str())
        .bind(seen)
        .bind(i64::from(asked == Asked::Entered))
        .bind(now()),
    )
    .await
}

async fn evicted(project: i64, pull: i64, head: &Commit) -> HostResult<bool> {
    let found: Option<i64> = sql("SELECT COUNT(*) FROM task_conflict_evictions
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3")?
    .bind(project)
    .bind(pull)
    .bind(head.as_str())
    .scalar()
    .await
    .map_err(error)?;
    Ok(found.unwrap_or(0) > 0)
}

async fn reentered(project: i64, pull: i64, head: &Commit, tip: &Commit) -> HostResult<bool> {
    let found: Option<i64> = sql("SELECT COUNT(*) FROM task_conflict_reentries
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3 AND base_sha = ?4")?
    .bind(project)
    .bind(pull)
    .bind(head.as_str())
    .bind(tip.as_str())
    .scalar()
    .await
    .map_err(error)?;
    Ok(found.unwrap_or(0) > 0)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn id(number: u64) -> HostResult<i64> {
    i64::try_from(number).map_err(|_| invalid())
}

fn invalid() -> Refusal {
    error(laravel::Error::msg("merge queue eviction"))
}

fn error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access the pull request's merge queue evictions.",
    )
}

fn sql(text: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection().map_err(error)?.query(text))
}

async fn execute(query: Query<'_>) -> HostResult<()> {
    query.statement().await.map_err(error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;

    fn commit(byte: char) -> Commit {
        Commit::parse(&byte.to_string().repeat(40)).unwrap()
    }

    fn event(id: &str, change: QueueChange) -> QueueEvent {
        QueueEvent {
            id: id.into(),
            change,
        }
    }

    fn removed(id: &str, reason: Option<&str>, head: Option<&Commit>) -> QueueEvent {
        event(
            id,
            QueueChange::Removed {
                reason: reason.map(Into::into),
                head: head.map(|head| head.as_str().to_owned()),
            },
        )
    }

    fn added(id: &str) -> QueueEvent {
        event(id, QueueChange::Added)
    }

    const X: char = 'a';
    const Y: char = 'b';

    fn member(head: char, seen: &str, asked: Asked) -> Member {
        Member {
            head: commit(head).as_str().to_owned(),
            seen: Some(seen.into()),
            confirmed: asked == Asked::Entered,
        }
    }

    fn told(head: char, reason: Option<&str>) -> Dequeue {
        Dequeue {
            head: commit(head).as_str().to_owned(),
            reason: reason.map(Into::into),
            placed: false,
            recorded_at: String::new(),
        }
    }

    /// The history of a pull request whose live head is [`X`].
    fn of(member: Option<Member>, dequeues: &[Dequeue]) -> History {
        History {
            head: commit(X).as_str().to_owned(),
            member,
            dequeues: dequeues.to_vec(),
            groups: Vec::new(),
            removals: BTreeMap::new(),
        }
    }

    fn exit(mut history: History, events: &[QueueEvent]) -> Exit {
        history.place(events);
        history.exit(events)
    }

    #[test]
    fn a_removal_is_placed_before_it_says_how_the_live_head_left() {
        const RED: &str = "CI_FAILURE";
        let conflict = Some(CONFLICT);
        let left = Exit::Left(CONFLICT);
        let (x, y) = (commit(X), commit(Y));
        let queued = |head, seen| Some(member(head, seen, Asked::Entered));
        let asked = |head, seen| Some(member(head, seen, Asked::Unanswered));
        let one = |reason, head| vec![added("a1"), removed("r1", reason, head)];
        let two = |first: &QueueEvent, reason, head| {
            vec![
                added("a1"),
                first.clone(),
                added("a2"),
                removed("r2", reason, head),
            ]
        };
        let y_left = removed("r1", Some(RED), Some(&y));
        let x_left = removed("r1", conflict, None);
        for (case, member, dequeues, events, exit) in [
            ("nothing happened", None, vec![], vec![], Exit::None),
            // GitHub names the head.
            ("named", None, vec![], one(conflict, Some(&x)), left),
            (
                "another head's",
                None,
                vec![],
                one(conflict, Some(&y)),
                Exit::None,
            ),
            (
                "no reason",
                None,
                vec![],
                one(None, Some(&x)),
                Exit::Unknown,
            ),
            // Its membership.
            (
                "known member",
                queued(X, "a1"),
                vec![],
                one(conflict, None),
                left,
            ),
            (
                "a group's commit",
                queued(X, "a1"),
                vec![],
                one(conflict, Some(&commit('f'))),
                left,
            ),
            (
                "mark left the window",
                queued(X, "a0"),
                vec![],
                one(conflict, None),
                left,
            ),
            (
                "not shown yet",
                queued(X, "a1"),
                vec![],
                vec![added("a1")],
                Exit::Unknown,
            ),
            (
                "older than the entry",
                queued(X, "r1"),
                vec![],
                one(conflict, Some(&x)),
                Exit::Unknown,
            ),
            (
                "never entered",
                asked(X, "r1"),
                vec![],
                one(conflict, Some(&x)),
                left,
            ),
            (
                "entered after all",
                asked(X, "a0"),
                vec![],
                vec![added("a1")],
                Exit::Unknown,
            ),
            (
                "another member's end",
                queued(Y, "a1"),
                vec![],
                one(Some(RED), None),
                Exit::None,
            ),
            (
                "another member's entry",
                queued(Y, "a0"),
                vec![],
                vec![added("a1")],
                Exit::None,
            ),
            // A delivery that named it.
            (
                "told",
                None,
                vec![told(X, conflict)],
                one(conflict, None),
                left,
            ),
            (
                "told without a reason",
                None,
                vec![told(X, None)],
                one(None, None),
                Exit::Unknown,
            ),
            (
                "told an unknown reason",
                None,
                vec![told(X, Some("UNKNOWN_REMOVAL_REASON"))],
                one(None, None),
                Exit::Unknown,
            ),
            (
                "the delivery's reason",
                None,
                vec![told(X, conflict)],
                one(None, Some(&x)),
                left,
            ),
            (
                "ahead of the events",
                None,
                vec![told(X, conflict)],
                one(Some(RED), Some(&y)),
                Exit::Unknown,
            ),
            (
                "ahead, unnamed",
                None,
                vec![told(X, conflict)],
                one(Some(RED), None),
                Exit::Unknown,
            ),
            (
                "caught up",
                None,
                vec![told(X, conflict)],
                two(&y_left, conflict, None),
                left,
            ),
            (
                "caught up, unnamed",
                None,
                vec![told(X, conflict)],
                two(&removed("r1", Some(RED), None), conflict, None),
                left,
            ),
            (
                "after another member",
                queued(Y, "a1"),
                vec![told(X, conflict)],
                two(&removed("r1", None, None), conflict, None),
                left,
            ),
            // A delivery that named another head.
            (
                "another head's delivery",
                None,
                vec![told(Y, conflict)],
                one(conflict, None),
                Exit::None,
            ),
            (
                "another head's, or a group's before it",
                None,
                vec![told(Y, conflict)],
                two(&removed("r1", conflict, Some(&commit('f'))), None, None),
                Exit::Unknown,
            ),
            (
                "another head's, past one with another reason",
                None,
                vec![told(Y, conflict)],
                two(
                    &removed("r1", Some("QUEUE_CLEARED"), Some(&commit('f'))),
                    conflict,
                    None,
                ),
                Exit::None,
            ),
            (
                "either head's",
                None,
                vec![told(X, conflict), told(Y, conflict)],
                one(conflict, None),
                Exit::Unknown,
            ),
            (
                "one each",
                None,
                vec![told(X, conflict), told(Y, conflict)],
                two(&x_left, conflict, None),
                left,
            ),
            // Nothing places it.
            ("nobody's", None, vec![], one(conflict, None), Exit::Unknown),
            (
                "nobody's, by hand",
                None,
                vec![],
                one(Some(state::MANUAL), None),
                Exit::Unknown,
            ),
            (
                "nobody's, but harmless",
                None,
                vec![],
                one(Some("QUEUE_CLEARED"), None),
                Exit::None,
            ),
            (
                "a later entry of nobody",
                queued(Y, "a1"),
                vec![],
                two(&y_left, conflict, None),
                Exit::Unknown,
            ),
            // A late delivery never explains a later removal of the same head.
            (
                "a late reason",
                queued(X, "a2"),
                vec![told(X, conflict)],
                two(&removed("r1", conflict, Some(&x)), None, None),
                Exit::Unknown,
            ),
            (
                "the newest of two",
                queued(X, "a2"),
                vec![told(X, conflict)],
                two(
                    &removed("r1", conflict, Some(&x)),
                    Some(state::MANUAL),
                    None,
                ),
                Exit::Left(state::MANUAL),
            ),
            (
                "reopened",
                queued(X, "a1"),
                vec![],
                vec![
                    removed("r1", conflict, Some(&x)),
                    event("o1", QueueChange::Reopened),
                ],
                Exit::None,
            ),
        ] {
            assert_eq!(
                super::tests::exit(of(member, &dequeues), &events),
                exit,
                "{case}"
            );
        }
        // An older removal may have left a full window.
        let mut full: Vec<_> = (1..QUEUE_EVENTS).map(|n| added(&format!("b{n}"))).collect();
        full.push(removed("r2", None, Some(&x)));
        let history = || of(None, &[told(X, conflict)]);
        assert_eq!(super::tests::exit(history(), &full), Exit::Unknown);
        assert_eq!(super::tests::exit(history(), &full[1..]), left);
    }

    /// What was placed, or only seen, while another head was live stays that way for a later head.
    #[test]
    fn a_new_head_never_takes_over_a_removal_seen_before_it() {
        let events = [added("a1"), removed("r1", Some(CONFLICT), None)];
        let mut history = of(None, &[]);
        history.place(&events);
        assert_eq!(history.exit(&events), Exit::Unknown);
        history.head = commit(Y).as_str().to_owned();
        history.place(&events);
        assert_eq!(history.exit(&events), Exit::None);
        assert!(!history.conflicted(&events));
    }

    /// GitHub delivers the earlier head's event again after its removal was placed.
    #[test]
    fn a_repeated_delivery_of_an_earlier_head_holds_nothing() {
        let (y, conflict) = (commit(Y), Some(CONFLICT));
        let events = [
            added("a1"),
            removed("r1", conflict, Some(&y)),
            added("a2"),
            removed("r2", conflict, None),
        ];
        let mut history = of(None, &[told(Y, conflict)]);
        history.place(&events[..2]);
        assert!(history.dequeues[0].placed);
        history.dequeues = vec![told(Y, conflict), told(X, conflict)];
        assert_eq!(exit(history.clone(), &events), Exit::Left(CONFLICT));
        // Alone it does not place the newer removal either.
        history.dequeues = vec![told(Y, conflict)];
        history.dequeues[0].placed = false;
        assert_eq!(exit(history, &events), Exit::Unknown);
    }

    /// A removal at a destroyed group's commit names no head, also when it was placed there before the group was known.
    #[test]
    fn a_merge_groups_commit_is_never_another_head() {
        let group = commit('f');
        for reason in [
            Some(state::MANUAL),
            Some("CI_FAILURE"),
            None,
            Some(CONFLICT),
        ] {
            let events = [added("a1"), removed("r1", reason, Some(&group))];
            let mut history = of(None, &[]);
            history.place(&events);
            assert_eq!(history.removals["r1"].head.as_deref(), Some(group.as_str()));
            history.groups = vec![group.as_str().to_owned()];
            assert_eq!(exit(history.clone(), &events), Exit::Unknown, "{reason:?}");

            // The head's own delivery places it, and another head's does not make it this one's.
            history.dequeues = vec![told(X, reason)];
            let own = reason.map_or(Exit::Unknown, Exit::Left);
            assert_eq!(exit(history.clone(), &events), own, "{reason:?}");
            history.dequeues = vec![told(Y, reason)];
            assert_eq!(exit(history, &events), Exit::None, "{reason:?}");
        }
    }

    #[test]
    fn a_delivery_is_never_spent_on_a_removal_it_does_not_fit() {
        let x = commit(X);
        let conflict = Some(CONFLICT);
        let events = [
            added("a1"),
            removed("r1", Some("QUEUE_CLEARED"), Some(&x)),
            added("a2"),
            removed("r2", conflict, None),
        ];
        let mut history = of(None, &[told(X, conflict)]);
        history.place(&events[..2]);
        assert!(!history.dequeues[0].placed && !history.removals["r1"].delivered);
        history.place(&events);
        assert!(history.dequeues[0].placed && history.removals["r2"].delivered);
        assert_eq!(history.exit(&events), Exit::Left(CONFLICT));
    }

    /// The first removal names a commit Orbit does not know, which may be this head's merge group.
    #[test]
    fn an_older_delivery_never_gives_a_later_removal_its_reason() {
        let (x, group) = (commit(X), commit('f'));
        let events = |reason| {
            [
                added("a1"),
                removed("r1", Some(CONFLICT), Some(&group)),
                added("a2"),
                removed("r2", reason, Some(&x)),
            ]
        };
        let mut history = of(None, &[told(X, Some(CONFLICT))]);
        history.place(&events(None)[..2]);
        assert_eq!(history.exit(&events(None)[..2]), Exit::Unknown);
        history.place(&events(None));
        assert!(!history.dequeues[0].placed && !history.removals["r2"].delivered);
        assert_eq!(history.exit(&events(None)), Exit::Unknown);
        for reason in [CONFLICT, state::MANUAL, "CI_FAILURE"] {
            let events = events(Some(reason));
            assert_eq!(exit(history.clone(), &events), Exit::Left(reason));
        }
    }

    async fn project() {
        default_connection()
            .unwrap()
            .query(
                "INSERT INTO projects (id, name, slug, code, source_access)
                 VALUES (1, 'p', 'p', 'PPP', 'github_app')",
            )
            .statement()
            .await
            .unwrap();
    }

    /// GitHub shows the entry of an unanswered request before its event: the removal from before the request never
    /// explains how that entry ended.
    #[laravel::test(app = crate::tests::app)]
    async fn an_entry_ahead_of_its_event_keeps_the_mark_of_its_request(_app: Application) {
        project().await;
        let head = commit(X);
        let events = [added("a1"), removed("r1", Some(CONFLICT), Some(&head))];
        remember(1, 5, &head, Some("r1".into()), Asked::Unanswered)
            .await
            .unwrap();
        for (events, mark) in [
            (events.to_vec(), "r1"),
            ([&events[..], &[added("a2")]].concat(), "a2"),
        ] {
            let mut live = QueueTarget::default();
            live.queued = true;
            live.events = events;
            assert_eq!(read(1, 5, &head, &live).await.unwrap(), Entry::Queued);
            let expected = member(X, mark, Asked::Entered);
            assert_eq!(membership(1, 5).await.unwrap(), Some(expected));
        }
    }

    #[laravel::test(app = crate::tests::app)]
    async fn a_claimed_pair_stays_spent_through_every_dequeue_cleanup(_app: Application) {
        project().await;
        let (head, tip) = (commit('a'), commit('c'));
        let ticket = || Ticket {
            again: Some(tip.clone()),
            seen: None,
        };
        record(1, 5, &head).await.unwrap();
        state::record_dequeue(1, 5, &head, Some(CONFLICT))
            .await
            .unwrap();
        // Two passes that both read the pair as open.
        let (first, second) =
            tokio::join!(ticket().claim(1, 5, &head), ticket().claim(1, 5, &head));
        assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);

        state::release_dequeue(1, 5).await.unwrap();
        state::observe(1, 5, &commit('b')).await.unwrap();
        let refused = ticket().claim(1, 5, &head).await.unwrap_err();
        assert_eq!(refused.code, "tasks.pr_merge.conflict");
        assert_eq!(spent_pair(&refused), Some((head.as_str(), tip.as_str())));
        assert_eq!(pulls(1).await.unwrap(), [5]);
        state::closed(1, 5).await.unwrap();
        assert_eq!(pulls(1).await.unwrap(), Vec::<u64>::new());

        // Only its merge ends it.
        state::remove(1, 5).await.unwrap();
        ticket().claim(1, 5, &head).await.unwrap();
        assert!(!evicted(1, 5, &head).await.unwrap());
    }

    /// An earlier head removed a second time for a different reason is not settled by its first removal:
    /// its new delivery still places the second unnamed removal even after a new head is live.
    #[test]
    fn a_different_reason_delivery_places_an_earlier_heads_later_removal() {
        let (x, y, group) = (commit(X), commit(Y), commit('f'));
        let events = [
            added("a1"),
            removed("r1", Some("CI_FAILURE"), Some(&group)),
            added("a2"),
            removed("r2", Some(state::MANUAL), None),
        ];

        // Exact replay of an earlier head evicted for CI_FAILURE, manually re-queued, manually removed,
        // and first observed after a new head moved in (so `r2.first_head == X`).
        let mut history = of(
            Some(member(Y, "a1", Asked::Entered)),
            &[told(Y, Some(state::MANUAL))],
        );
        history.groups = vec![group.as_str().to_owned()];
        history.removals.insert(
            "r1".into(),
            Removal {
                head: Some(y.as_str().to_owned()),
                first_head: y.as_str().to_owned(),
                delivered: false,
            },
        );
        history.removals.insert(
            "r2".into(),
            Removal {
                head: None,
                first_head: x.as_str().to_owned(),
                delivered: false,
            },
        );
        history.place(&events);
        assert_eq!(history.removals["r2"].head.as_deref(), Some(y.as_str()));
        assert!(history.dequeues[0].placed);
        assert_eq!(history.exit(&events), Exit::None);

        // Even if `r1` (CI_FAILURE) was never placed, `r2` (MANUAL) is the sole open removal fitting MANUAL.
        let mut unplaced_first = of(None, &[told(Y, Some(state::MANUAL))]);
        unplaced_first.groups = vec![group.as_str().to_owned()];
        unplaced_first.place(&events);
        assert_eq!(
            unplaced_first.removals["r2"].head.as_deref(),
            Some(y.as_str())
        );
        assert_eq!(unplaced_first.exit(&events), Exit::None);

        // Fail-closed controls:
        // 1. Same reason as an already-placed removal of Y -> could be a repeated delivery -> stays Unknown.
        let same_reason = [
            added("a1"),
            removed("r1", Some(state::MANUAL), Some(&y)),
            added("a2"),
            removed("r2", Some(state::MANUAL), None),
        ];
        assert_eq!(
            exit(of(None, &[told(Y, Some(state::MANUAL))]), &same_reason),
            Exit::Unknown
        );

        // 2. Earlier placed removal of Y has no known reason -> could match -> stays Unknown.
        let unknown_first = [
            added("a1"),
            removed("r1", None, Some(&y)),
            added("a2"),
            removed("r2", Some(state::MANUAL), None),
        ];
        assert_eq!(
            exit(of(None, &[told(Y, Some(state::MANUAL))]), &unknown_first),
            Exit::Unknown
        );

        // 3. Earlier placed removal of Y aged out of the 20-event window -> reason unknown -> stays Unknown.
        let mut aged_out = of(None, &[told(Y, Some(state::MANUAL))]);
        aged_out.removals.insert(
            "r0".into(),
            Removal {
                head: Some(y.as_str().to_owned()),
                first_head: y.as_str().to_owned(),
                delivered: true,
            },
        );
        assert_eq!(
            exit(
                aged_out,
                &[added("a2"), removed("r2", Some(state::MANUAL), None)]
            ),
            Exit::Unknown
        );

        // 4. Both Y and live head X have unplaced MANUAL deliveries with only one open removal -> ambiguous.
        let mut both = of(
            Some(member(Y, "a1", Asked::Entered)),
            &[told(Y, Some(state::MANUAL)), told(X, Some(state::MANUAL))],
        );
        both.groups = vec![group.as_str().to_owned()];
        assert_eq!(exit(both, &events), Exit::Unknown);

        // 5. Two open removals that both fit MANUAL -> ambiguous.
        let two_fitting = [
            added("a1"),
            removed("r1", None, None),
            added("a2"),
            removed("r2", Some(state::MANUAL), None),
        ];
        assert_eq!(
            exit(of(None, &[told(Y, Some(state::MANUAL))]), &two_fitting),
            Exit::Unknown
        );
    }

    #[laravel::test(app = crate::tests::app)]
    async fn observe_records_removals_while_held_without_touching_membership(_app: Application) {
        project().await;
        let (old, next) = (commit(Y), commit(X));
        let mut live = QueueTarget::default();
        live.events = vec![added("a1"), removed("r1", Some(state::MANUAL), None)];
        observe(1, 5, &old, &live).await.unwrap();
        assert_eq!(membership(1, 5).await.unwrap(), None);
        // Once `next` becomes live, `r1` was already seen on `old`, so `next` is open even without a delivery.
        assert!(matches!(read(1, 5, &next, &live).await, Ok(Entry::Open(_))));
    }
}
