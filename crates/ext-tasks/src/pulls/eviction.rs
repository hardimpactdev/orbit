//! How often one of Orbit's own pull requests enters the merge queue of `main` again after GitHub evicted it for a merge
//! conflict (`task/publish-and-merge`): once per head and tip of `main`.
//!
//! GitHub evicts clean work too, when it was tested on top of a predecessor that failed, and can keep answering that a
//! conflicting head is mergeable. Only the queue's own validation tells the two apart, so an evicted head gets one more
//! entry on each tip, and a second eviction holds that pair. What decides is kept apart from the last dequeue in
//! [`state`], which every accepted queue request clears.
//!
//! [`read`] takes the pull request's membership, head, queue events and the tip from one GitHub answer. The order of the
//! events decides, never a time. A delivery comes late, twice or out of order and does not say which removal it means, so
//! it never explains one that a later entry may have ended with.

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
    entry: Allowance,
    /// The newest queue event before the request.
    seen: Option<String>,
}

/// The head Orbit last queued, or saw queued.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    seen: Option<String>,
    /// Whether GitHub accepted the request or showed the head queued. An unconfirmed one may never have entered.
    confirmed: bool,
}

/// What a queue request uses up. Each tip is the one of `main` in the read that opened it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Allowance {
    /// Nothing: no eviction of this head is known.
    Ordinary,
    /// The pair of the head and this tip, though the entry is ordinary: a removal nobody can place may have been the
    /// head's conflict eviction, and its delivery still to come.
    Unplaced(Commit),
    /// The one re-entry of an evicted head on this tip.
    Again(Commit),
}

/// What the last `dequeued` delivery that named a head said. A destroyed group names a synthetic commit and is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Told {
    Nothing,
    /// It was removed, without a known reason.
    Removed,
    RemovedFor(&'static str),
}

/// The head Orbit last knew queued.
#[derive(Debug, Clone, Copy)]
enum Known<'a> {
    Nobody,
    This(&'a Member),
    Other(&'a str, &'a Member),
}

/// What the Hub recorded about one head.
#[derive(Debug, Clone, Copy)]
struct Records<'a> {
    member: Known<'a>,
    told: Told,
    /// Whether GitHub evicted the head for a merge conflict before.
    evicted: bool,
}

/// How the live head last left the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    /// Nothing shows that this head was in the queue since it last could enter.
    None,
    /// A removal that may have been this head's conflict eviction, but nothing says whose it was.
    Unplaced,
    /// It was, and GitHub does not say why it left.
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

impl Member {
    /// The queue events after this membership began. An event past the bounded window is older than everything in it.
    fn since<'a>(&self, events: &'a [QueueEvent]) -> &'a [QueueEvent] {
        let seen = events
            .iter()
            .position(|event| Some(&event.id) == self.seen.as_ref());
        &events[seen.map_or(0, |at| at + 1)..]
    }
}

fn removals(events: &[QueueEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event.change, QueueChange::Removed { .. }))
        .count()
}

/// How `head` last left the queue.
fn exit(head: &Commit, events: &[QueueEvent], records: Records<'_>) -> Exit {
    let Records {
        member,
        told,
        evicted,
    } = records;
    let (confirmed, ended) = match member {
        Known::This(member) => (member.confirmed, !member.since(events).is_empty()),
        Known::Nobody | Known::Other(..) => (false, false),
    };
    let last = events.last().map(|event| &event.change);
    let (reason, named) = match last {
        Some(QueueChange::Reopened) => return Exit::None,
        Some(QueueChange::Removed { reason, head }) => (reason.as_deref(), head.as_deref()),
        // GitHub has not shown the removal yet.
        Some(QueueChange::Added) if ended => return Exit::Unknown,
        Some(QueueChange::Added) | None => {
            return if confirmed || told != Told::Nothing || evicted {
                Exit::Unknown
            } else {
                Exit::None
            };
        }
    };
    if confirmed && !ended {
        // The newest removal is older than this membership.
        return Exit::Unknown;
    }
    if named != Some(head.as_str()) && !ended {
        let pointed = told != Told::Nothing || (named.is_none() && evicted);
        if let Known::Other(other, member) = member {
            // The other head's entry ended with the first removal after it. A later one ended a later entry.
            let since = removals(member.since(events));
            let entered = member.confirmed || told == Told::Nothing;
            if named == Some(other) || (since == 1 && entered) {
                // A delivery that names this head all the same may be ahead of the events.
                return match told {
                    Told::Removed | Told::RemovedFor(CONFLICT) => Exit::Unplaced,
                    Told::Nothing | Told::RemovedFor(_) => Exit::None,
                };
            }
            if since == 0 && member.confirmed {
                // Neither that entry's end nor what came after it shows yet.
                return if pointed { Exit::Unknown } else { Exit::None };
            }
        }
        if !pointed {
            let conflict = known(reason).is_none_or(|reason| reason == CONFLICT);
            return if named.is_none() && conflict {
                Exit::Unplaced
            } else {
                Exit::None
            };
        }
    }
    if let Some(reason) = known(reason) {
        return Exit::Left(reason);
    }
    // The delivery may be about any removal so far, also one that left the window.
    match told {
        Told::RemovedFor(reason) if removals(events) == 1 && events.len() < QUEUE_EVENTS => {
            Exit::Left(reason)
        }
        _ => Exit::Unknown,
    }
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
    let membership = membership(project, pull).await?;
    let member = match &membership {
        None => Known::Nobody,
        Some((of, member)) if of == head.as_str() => Known::This(member),
        Some((of, member)) => Known::Other(of, member),
    };
    if live.queued {
        let added = events
            .iter()
            .rev()
            .find(|event| event.change == QueueChange::Added)
            .map(|event| event.id.clone());
        // Until GitHub shows this entry, what was newest before the request stays the mark.
        let seen = match member {
            Known::This(member) if added.is_none() || added != newest => member.seen.clone(),
            _ => added,
        };
        let member = Member {
            seen,
            confirmed: true,
        };
        remember(project, pull, head, member).await?;
        return Ok(Entry::Queued);
    }
    let recorded = state::read(project, number).await?;
    let noted = recorded.reason_for(head);
    let mut evicted = evicted(project, pull, head).await?;
    let records = Records {
        member,
        told: told(project, pull, head).await?,
        evicted,
    };
    let exit = exit(head, events, records);
    let shown = events.iter().any(|event| {
        matches!(&event.change, QueueChange::Removed { reason, head: Some(named) }
            if named == head.as_str() && known(reason.as_deref()) == Some(CONFLICT))
    });
    if !evicted && (shown || exit == Exit::Left(CONFLICT)) {
        record(project, number, head).await?;
        evicted = true;
    }
    if let Some(hold) = recorded.settled_hold(head) {
        return Err(hold);
    }
    match exit {
        Exit::None | Exit::Unplaced => {}
        Exit::Unknown => return Err(state::dequeue_pending(head)),
        // What the lost, late or still missing delivery would have recorded.
        Exit::Left(reason) => {
            if noted != Some(reason) && (noted.is_some() || state::holds(reason)) {
                state::record_dequeue(project, number, head, Some(reason)).await?;
            }
            if let Some(hold) = state::read(project, number).await?.settled_hold(head) {
                return Err(hold);
            }
        }
    }
    let tip = || {
        live.default_tip
            .as_deref()
            .and_then(Commit::parse)
            .ok_or_else(|| github_error(Error::Response))
    };
    let entry = if evicted {
        let tip = tip()?;
        if reentered(project, pull, head, &tip).await? {
            return Err(spent(head, &tip));
        }
        Allowance::Again(tip)
    } else if exit == Exit::Unplaced {
        Allowance::Unplaced(tip()?)
    } else {
        Allowance::Ordinary
    };
    Ok(Entry::Open(Ticket {
        entry,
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
        if let Allowance::Unplaced(tip) | Allowance::Again(tip) = &self.entry {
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
            if !claimed && matches!(self.entry, Allowance::Again(_)) {
                return Err(spent(head, tip));
            }
        }
        let member = Member {
            seen: self.seen,
            confirmed: false,
        };
        remember(project, pull, head, member).await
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
                reason = excluded.reason, recorded_at = excluded.recorded_at",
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
        Some((of, _)) if of != head.as_str() => Ok(()),
        _ => record(project, number, head).await,
    }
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

async fn told(project: i64, pull: i64, head: &Commit) -> HostResult<Told> {
    let row = sql("SELECT reason FROM task_queue_dequeues
         WHERE project_id = ?1 AND pull_request = ?2 AND head_sha = ?3")?
    .bind(project)
    .bind(pull)
    .bind(head.as_str())
    .select_one()
    .await
    .map_err(error)?;
    let Some(row) = row else {
        return Ok(Told::Nothing);
    };
    let reason = row.try_get::<Option<String>>(0).map_err(error)?;
    Ok(known(reason.as_deref()).map_or(Told::Removed, Told::RemovedFor))
}

/// The head whose membership is recorded, with it.
async fn membership(project: i64, pull: i64) -> HostResult<Option<(String, Member)>> {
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
        let member = Member {
            seen: row.try_get(1).map_err(error)?,
            confirmed: row.try_get::<i64>(2).map_err(error)? == 1,
        };
        Ok((row.try_get(0).map_err(error)?, member))
    })
    .transpose()
}

async fn remember(project: i64, pull: i64, head: &Commit, member: Member) -> HostResult<()> {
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
        .bind(member.seen)
        .bind(i64::from(member.confirmed))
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

    fn queued_after(seen: &str) -> Member {
        Member {
            seen: Some(seen.into()),
            confirmed: true,
        }
    }

    #[test]
    fn only_a_removal_of_this_head_explains_how_it_left() {
        let (x, y) = (commit('a'), commit('b'));
        let conflict = Exit::Left(CONFLICT);
        let r = |head| removed("r1", Some("merge_conflict"), head);
        let known = queued_after("a1");
        let old = queued_after("r1");
        let tried = Member {
            confirmed: false,
            ..queued_after("r1")
        };
        for (case, events, member, told, exit) in [
            (
                "nothing happened",
                vec![],
                Known::Nobody,
                Told::Nothing,
                Exit::None,
            ),
            (
                "named",
                vec![added("a1"), r(Some(&x))],
                Known::Nobody,
                Told::Nothing,
                conflict,
            ),
            (
                "an earlier head's",
                vec![added("a1"), r(Some(&y))],
                Known::Nobody,
                Told::Nothing,
                Exit::None,
            ),
            (
                "nobody's",
                vec![added("a1"), r(None)],
                Known::Nobody,
                Told::Nothing,
                Exit::Unplaced,
            ),
            (
                "known member",
                vec![added("a1"), r(None)],
                Known::This(&known),
                Told::Nothing,
                conflict,
            ),
            (
                "told",
                vec![r(None)],
                Known::Nobody,
                Told::Removed,
                conflict,
            ),
            // The mark left the bounded window, so everything in it is newer.
            (
                "past the window",
                vec![r(None)],
                Known::This(&known),
                Told::Nothing,
                conflict,
            ),
            (
                "not shown yet",
                vec![added("a1")],
                Known::This(&known),
                Told::Nothing,
                Exit::Unknown,
            ),
            (
                "no events yet",
                vec![],
                Known::Nobody,
                Told::RemovedFor(CONFLICT),
                Exit::Unknown,
            ),
            (
                "older than the entry",
                vec![r(Some(&x))],
                Known::This(&old),
                Told::RemovedFor(CONFLICT),
                Exit::Unknown,
            ),
            // A request without an answer may never have entered: the older removal still decides.
            (
                "never entered",
                vec![r(Some(&x))],
                Known::This(&tried),
                Told::Nothing,
                conflict,
            ),
            (
                "entered after all",
                vec![r(None), added("a2")],
                Known::This(&tried),
                Told::Nothing,
                Exit::Unknown,
            ),
            (
                "the newest of two",
                vec![
                    r(Some(&x)),
                    added("a2"),
                    removed("r2", Some("MANUAL"), None),
                ],
                Known::This(&tried),
                Told::RemovedFor(CONFLICT),
                Exit::Left(state::MANUAL),
            ),
            (
                "no reason",
                vec![removed("r1", None, Some(&x))],
                Known::Nobody,
                Told::Nothing,
                Exit::Unknown,
            ),
            (
                "the delivery's reason",
                vec![removed("r1", None, Some(&x))],
                Known::Nobody,
                Told::RemovedFor(CONFLICT),
                conflict,
            ),
            (
                "reopened",
                vec![r(Some(&x)), event("o1", QueueChange::Reopened)],
                Known::This(&known),
                Told::Nothing,
                Exit::None,
            ),
        ] {
            let records = Records {
                member,
                told,
                evicted: false,
            };
            assert_eq!(super::exit(&x, &events, records), exit, "{case}");
        }
    }

    /// A delivery does not say which removal it means.
    #[test]
    fn a_delivery_never_explains_a_removal_it_may_not_mean() {
        let x = commit('a');
        let member = queued_after("a2");
        let exit = |events: &[QueueEvent], member, told| {
            let records = Records {
                member,
                told,
                evicted: true,
            };
            super::exit(&x, events, records)
        };
        let late = Told::RemovedFor(CONFLICT);
        let again = |reason, named| {
            [
                removed("r1", Some(CONFLICT), None),
                added("a2"),
                removed("r2", reason, named),
            ]
        };
        for named in [None, Some(&x)] {
            for reason in [None, Some("UNKNOWN_REMOVAL_REASON")] {
                let events = again(reason, named);
                let unexplained = exit(&events, Known::This(&member), late);
                assert_eq!(unexplained, Exit::Unknown);
            }
            let events = again(Some(CONFLICT), named);
            let explained = exit(&events, Known::This(&member), Told::Nothing);
            assert_eq!(explained, Exit::Left(CONFLICT));
        }
        // An earlier removal may have left the full window.
        let mut full: Vec<_> = (1..QUEUE_EVENTS).map(|n| added(&format!("b{n}"))).collect();
        full.push(removed("r2", None, Some(&x)));
        assert_eq!(exit(&full, Known::Nobody, late), Exit::Unknown);
        assert_eq!(exit(&full[1..], Known::Nobody, late), Exit::Left(CONFLICT));
    }

    /// Another head Orbit knew queued owns the removal that ended its entry, and none after it.
    #[test]
    fn another_heads_membership_owns_only_the_removal_that_ended_it() {
        let (x, y) = (commit('a'), commit('b'));
        let known = queued_after("a1");
        let refused = Member {
            confirmed: false,
            ..known.clone()
        };
        let conflict = |id, head| removed(id, Some(CONFLICT), head);
        let own = [added("a1"), conflict("r1", None)];
        let later = |reason| {
            [
                added("a1"),
                removed("r1", Some("QUEUE_CLEARED"), Some(&y)),
                added("a2"),
                removed("r2", reason, None),
            ]
        };
        let told = Told::RemovedFor(CONFLICT);
        for (case, events, member, told, exit) in [
            ("its own end", &own[..], &known, Told::Nothing, Exit::None),
            (
                "a delivery after a push",
                &own[..],
                &known,
                told,
                Exit::Unplaced,
            ),
            (
                "its end not shown yet",
                &own[..1],
                &known,
                told,
                Exit::Unknown,
            ),
            (
                "a later entry",
                &later(Some(CONFLICT))[..],
                &known,
                told,
                Exit::Left(CONFLICT),
            ),
            (
                "a later entry nobody explains",
                &later(None)[..],
                &known,
                Told::Removed,
                Exit::Unknown,
            ),
            (
                "a late reason",
                &later(None)[..],
                &known,
                told,
                Exit::Unknown,
            ),
            (
                "a later entry nobody places",
                &later(Some(CONFLICT))[..],
                &known,
                Told::Nothing,
                Exit::Unplaced,
            ),
            (
                "a later entry cleared",
                &later(Some("QUEUE_CLEARED"))[..],
                &known,
                Told::Nothing,
                Exit::None,
            ),
            (
                "named after it",
                &[added("a1"), conflict("r1", Some(&y))][..],
                &known,
                told,
                Exit::Unplaced,
            ),
            // The other head's request may never have entered, so a delivery for this one decides.
            (
                "an unanswered request",
                &own[..],
                &refused,
                told,
                Exit::Left(CONFLICT),
            ),
        ] {
            let records = Records {
                member: Known::Other(y.as_str(), member),
                told,
                evicted: false,
            };
            assert_eq!(super::exit(&x, events, records), exit, "{case}");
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
        let head = commit('a');
        let events = [added("a1"), removed("r1", Some(CONFLICT), Some(&head))];
        let asked = Member {
            confirmed: false,
            ..queued_after("r1")
        };
        remember(1, 5, &head, asked).await.unwrap();
        for (events, mark) in [
            (events.to_vec(), "r1"),
            ([&events[..], &[added("a2")]].concat(), "a2"),
        ] {
            let mut live = QueueTarget::default();
            live.queued = true;
            live.events = events;
            assert_eq!(read(1, 5, &head, &live).await.unwrap(), Entry::Queued);
            let expected = (head.as_str().to_owned(), queued_after(mark));
            assert_eq!(membership(1, 5).await.unwrap(), Some(expected));
        }
    }

    #[laravel::test(app = crate::tests::app)]
    async fn a_claimed_pair_stays_spent_through_every_dequeue_cleanup(_app: Application) {
        project().await;
        let (head, tip) = (commit('a'), commit('c'));
        let ticket = || Ticket {
            entry: Allowance::Again(tip.clone()),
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
}
