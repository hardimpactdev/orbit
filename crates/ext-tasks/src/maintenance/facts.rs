//! Keeps the node that runs Metrics on the facts that the Tasks report is computed from ([`orbit_proto::task_insights`]).
//!
//! The Hub's records are the history, and each top-level task has the revision of its latest change (`task_fact_revisions`).
//! The node says how far its copy is, and [`step`] sends the tasks that changed after that, in the order of their revisions,
//! one bounded page at a time. So nothing about the node is recorded here: a first copy, what it missed and a Hub that
//! restarted halfway all go on from the node's own cursor. A copy that no page can follow is made anew: one of another epoch,
//! from before the database was restored, or one with a gap that is not repaired by going on.
//!
//! The seed of a new copy has only the tasks that can matter ([`SEED`]). They are found by indexes on their state and times, so
//! it takes as much as the report needs and not as much as there is. After the seed the tasks that changed are sent ([`CHANGED`]),
//! also one that went. One that cannot matter is not read then either, and nothing is said about it unless a copy can have it.
//!
//! [`tick`] does all of that, in the background only. A request for the report and a scrape read no facts and send none.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Mutex, MutexGuard, PoisonError},
};

use chrono::{DateTime, SubsecRound as _, TimeDelta, Utc};
use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult, SCRAPE_SECONDS,
    task_insights::{
        Agent, Change, Changes, Cursor, FORMAT, Facts, FactsCall, PAGE, RollingQuery, Start,
        Unavailable, Usage, horizon,
    },
};
use tokio::sync::Notify;
use uuid::Uuid;

use super::insights;

/// How often the node is brought up to date. A request is refused from a change until then, so it is short. While nothing
/// changed it takes a look at the newest revision, and the node is not asked.
pub(crate) const PERIOD: std::time::Duration = std::time::Duration::from_secs(2);

/// What the Hub remembers of the node until it restarts, to leave it alone while there is nothing to tell.
#[derive(Debug, Default)]
pub(crate) struct Follower {
    known: Mutex<Known>,
    /// Tells the scrapes that wait that a [`tick`] is over.
    looked: Notify,
}

#[derive(Debug, Default)]
struct Known {
    /// The node and how far it said it was.
    node: Option<(String, Cursor)>,
    /// The last time that the node had everything.
    complete: Option<Complete>,
    /// Whether the last attempt failed, which the log says once.
    failing: bool,
}

/// A node had every change up to `revision` at `at`.
#[derive(Debug, Clone)]
struct Complete {
    node: String,
    epoch: Uuid,
    revision: u64,
    at: DateTime<Utc>,
}

/// How old [`Complete`] may be for a scrape: the time from one to the next. [`tick`] renews it every [`PERIOD`], so it only gets old
/// when the node cannot follow.
const EXPIRES: TimeDelta = TimeDelta::seconds(SCRAPE_SECONDS);

/// How long a scrape waits for the node to get the newest change: more than two [`PERIOD`]s, and so short that the node can still
/// answer within the 10 seconds that Prometheus gives a scrape.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the node can answer a scrape.
enum Standing {
    /// It has every change that the scrape needs.
    Ready,
    /// It lacks one that the next [`tick`] sends.
    Following,
    /// It has no copy, did not follow for [`EXPIRES`], or did not take what the last [`tick`] sent.
    Lost,
}

impl Follower {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The node is not where it was, so the next [`tick`] asks it.
    pub(super) fn ask_again(&self) {
        self.known().node = None;
    }

    /// The rolling summary to ask `node` for at `now`. It has to include every change that is on record, of which this reads the
    /// newest revision and nothing else. While the node lacks one, this waits for the next [`tick`]s. `None` when it does not get
    /// it: what it has instead could say that something did not happen.
    pub(super) async fn rolling(
        &self,
        db: &Connection,
        node: &str,
        now: DateTime<Utc>,
    ) -> laravel::Result<Option<RollingQuery>> {
        let head = head(db).await?;
        let ready = async {
            loop {
                // Made before the look at the node, so that no tick between the two is missed.
                let looked = self.looked.notified();
                match self.standing(node, head, now) {
                    Standing::Ready => break true,
                    Standing::Lost => break false,
                    Standing::Following => looked.await,
                }
            }
        };
        let ready = tokio::time::timeout(PATIENCE, ready).await;
        // The facts have whole milliseconds, to which a time is rounded. So what is on record can have the one of `now`, and the
        // window ends right after that.
        let until = now.round_subsecs(3) + TimeDelta::milliseconds(1);
        Ok(ready.unwrap_or(false).then_some(RollingQuery {
            until,
            epoch: head.epoch,
            revision: head.revision,
        }))
    }

    fn standing(&self, node: &str, head: Head, now: DateTime<Utc>) -> Standing {
        let known = self.known();
        let complete = known.complete.as_ref();
        let Some(complete) = complete.filter(|one| one.node == node && now - one.at < EXPIRES)
        else {
            return Standing::Lost;
        };
        if complete.epoch == head.epoch && complete.revision >= head.revision {
            Standing::Ready
        } else if known.failing {
            Standing::Lost
        } else {
            Standing::Following
        }
    }
}

/// The most bytes of facts in a page of more than one task. Sealed for the node, such a page is still well below 1 MiB.
const BYTES: usize = 400 * 1024;

/// The Activities of an operator on a ready task that make it not touchless. Moving a task from the backlog to todo
/// (`task:update`) and the `task:finish` of an edit loop, `task:step` and `task:park` are its intended path, so they do not count.
const OPERATOR_VERBS: [&str; 8] = [
    "task:start",
    "task:wake",
    "task:turn",
    "task:resolve-conflicts",
    "task:complete",
    "task:request-changes",
    "task:model-set",
    "task:cancel",
];

/// The newest change that is on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Head {
    pub epoch: Uuid,
    pub revision: u64,
}

impl Head {
    /// Whether the pages after `cursor` complete the copy.
    pub(super) fn follows(self, cursor: Cursor) -> bool {
        cursor.epoch == Some(self.epoch)
            && (cursor.revision < self.revision
                || (cursor.revision == self.revision && !cursor.gap))
    }

    fn reached(self, cursor: Cursor) -> bool {
        self.follows(cursor) && cursor.revision == self.revision
    }
}

pub(super) async fn head(db: &Connection) -> laravel::Result<Head> {
    let row = db
        .query(
            "SELECT epoch, (SELECT coalesce(max(revision), 0) FROM task_fact_revisions) FROM counter_epoch",
        )
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg("the Hub's records have no epoch"))?;
    let epoch = Uuid::parse_str(&row.try_get::<String>(0)?);
    Ok(Head {
        epoch: epoch.map_err(|_| laravel::Error::msg("the epoch of the records is unreadable"))?,
        revision: row.try_get(1)?,
    })
}

/// Brings the copy on the Metrics node up to date. Without a node there is nothing to do. One that does not answer is tried
/// again at the next tick.
pub(crate) async fn tick() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    let follower = laravel::resolve::<Follower>()
        .await
        .map_err(crate::database_error)?;
    let at = Utc::now();
    let Some(node) = insights::node(&*host).await? else {
        *follower.known() = Known::default();
        follower.looked.notify_waiters();
        return Ok(());
    };
    let known = follower.known().node.take();
    let known = known.and_then(|(of, cursor)| (of == node).then_some(cursor));
    let result = follow(&*host, &host.database()?, &node, known).await;
    let failed = result.is_err();
    {
        let mut state = follower.known();
        if failed && !state.failing {
            tracing::warn!("the Metrics node does not take the task facts; Orbit goes on trying");
        }
        state.failing = failed;
        if let Ok(cursor) = &result
            && let Some(epoch) = cursor.epoch
        {
            state.complete = Some(Complete {
                node: node.clone(),
                epoch,
                revision: cursor.revision,
                at,
            });
        }
        state.node = result.as_ref().ok().map(|cursor| (node, *cursor));
    }
    follower.looked.notify_waiters();
    match result {
        // It says so to whoever asks for the report.
        Err(refusal) if refusal.status == 503 => Ok(()),
        other => other.map(drop),
    }
}

/// Sends `node` every page there is after its cursor, which is `known` or asked for, and answers where it is then.
async fn follow(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    known: Option<Cursor>,
) -> HostResult<Cursor> {
    let mut cursor = match known {
        Some(cursor) => cursor,
        None => host.metrics_task_facts(node, &FactsCall::Ask).await?,
    };
    while !head(db)
        .await
        .map_err(crate::database_error)?
        .reached(cursor)
    {
        let page = page(db, cursor, Utc::now())
            .await
            .map_err(crate::database_error)?;
        let next = host
            .metrics_task_facts(node, &FactsCall::Apply(page))
            .await?;
        // It took nothing, so the same page would come again.
        if next == cursor {
            return Err(Unavailable::Node.refusal());
        }
        cursor = next;
    }
    Ok(cursor)
}

/// The tasks a new copy can need, with their revisions: those that are open and out of the backlog, those that started, ended or
/// merged, were flagged or had a run fail since the day `?3`, those whose unmerged pull request is open, and those that have not
/// ended and whose open pull request is red. The time of day is left to [`Facts::matter`], as stored times differ in their form
/// after the date.
///
/// Each part reads only its own range of an index. The indexes on tasks are named, as SQLite would rather go through every task
/// without a parent, which is the whole history. The `+` leaves the number of a pull request without an affinity, which the
/// index on the publications does not have either.
const SEED: &str = "SELECT DISTINCT r.task_id, r.revision, 1, 0
     FROM (SELECT id FROM tasks INDEXED BY tasks_group_ended
           WHERE parent_id IS NULL AND ended_at IS NULL AND status <> 'backlog'
           UNION ALL SELECT id FROM tasks INDEXED BY tasks_group_ended WHERE parent_id IS NULL AND ended_at >= ?3
           UNION ALL SELECT id FROM tasks INDEXED BY tasks_group_merged WHERE parent_id IS NULL AND merged_at >= ?3
           UNION ALL SELECT id FROM tasks INDEXED BY tasks_group_started WHERE parent_id IS NULL AND started_at >= ?3
           UNION ALL SELECT task_id FROM task_attention_events WHERE flagged_at >= ?3
           UNION ALL SELECT task_id FROM task_turn_failures WHERE failed_at >= ?3
           UNION ALL SELECT p.task_id FROM pull_requests q
                     CROSS JOIN task_publications p ON json_extract(p.pull_request, '$.number') = +q.number
                     CROSS JOIN tasks t ON t.id = p.task_id AND t.project_id = q.project_id
                     WHERE q.state = 'open' AND t.merged_at IS NULL
           UNION ALL SELECT p.task_id FROM task_pull_state s INDEXED BY task_pull_state_red
                     CROSS JOIN task_publications p ON json_extract(p.pull_request, '$.number') = +s.pull_request
                     CROSS JOIN tasks t ON t.id = p.task_id AND t.project_id = s.project_id
                     WHERE s.open = 1 AND s.failed_at IS NOT NULL AND t.ended_at IS NULL) e
     CROSS JOIN task_fact_revisions r ON r.task_id = e.id
     WHERE r.revision > ?1 AND r.revision <= ?2
     ORDER BY r.revision LIMIT ?4";

/// The tasks that changed after a revision, with whether each can matter, by the same rule as in [`SEED`] but asked of the one
/// task, and whether a copy can have it. One that is neither is left out: a task of the archive, or one that went before it was
/// ever sent.
const CHANGED: &str = "SELECT r.task_id, r.revision, EXISTS (
         SELECT 1 FROM tasks t LEFT JOIN task_publications p ON p.task_id = t.id
         WHERE t.id = r.task_id AND t.parent_id IS NULL
           AND ((t.ended_at IS NULL AND t.status <> 'backlog')
                OR t.ended_at >= ?3 OR t.merged_at >= ?3 OR t.started_at >= ?3
                OR EXISTS (SELECT 1 FROM task_attention_events v WHERE v.task_id = t.id AND v.flagged_at >= ?3)
                OR EXISTS (SELECT 1 FROM task_turn_failures f WHERE f.task_id = t.id AND f.failed_at >= ?3)
                OR (t.merged_at IS NULL AND EXISTS (
                    SELECT 1 FROM pr_sources s CROSS JOIN pull_requests q
                    WHERE s.project_id = t.project_id AND q.project_id = s.project_id
                      AND q.repository_id = s.repository_id AND q.number = json_extract(p.pull_request, '$.number')
                      AND q.state = 'open'))
                OR (t.ended_at IS NULL AND EXISTS (
                    SELECT 1 FROM task_pull_state s
                    WHERE s.project_id = t.project_id AND s.pull_request = json_extract(p.pull_request, '$.number')
                      AND s.open = 1 AND s.failed_at IS NOT NULL)))) AS matters, r.sent
     FROM task_fact_revisions r
     WHERE r.revision > ?1 AND r.revision <= ?2 AND (matters OR r.sent)
     ORDER BY r.revision LIMIT ?4";

/// Records that a copy can have `tasks` from here on.
async fn sending(db: &Connection, tasks: &[i64]) -> laravel::Result<()> {
    if !tasks.is_empty() {
        db.query("UPDATE task_fact_revisions SET sent = 1 WHERE sent = 0 AND task_id IN (SELECT value FROM json_each(?1))")
            .bind(insights::json(&tasks)?)
            .statement()
            .await?;
    }
    Ok(())
}

/// The page after `cursor` at `now`, or the first one of a new copy. Any later change of a task in it has a later revision, so
/// it comes again.
pub(super) async fn page(
    db: &Connection,
    cursor: Cursor,
    now: DateTime<Utc>,
) -> laravel::Result<Changes> {
    let head = head(db).await?;
    let going_on = cursor.copy.filter(|_| head.follows(cursor));
    let (copy, start, after, seed) = if let Some(copy) = going_on {
        (copy, None, cursor.revision, cursor.seed)
    } else {
        let start = Start {
            replaces: cursor.copy,
            seed: head.revision,
        };
        (Uuid::new_v4(), Some(start), 0, start.seed)
    };
    // A task that changes during the seed gets a later revision, so nothing before its end tells of one that the copy has.
    let seeding = start.is_some() || after < seed;
    let (select, end) = if seeding {
        (SEED, seed)
    } else {
        (CHANGED, head.revision)
    };
    let since = horizon(now);
    let integer = |revision: u64| i64::try_from(revision).unwrap_or(i64::MAX);
    let changed = db
        .query(select)
        .bind(integer(after))
        .bind(integer(end))
        .bind(since.format("%Y-%m-%d").to_string())
        .bind(i64::try_from(PAGE).unwrap_or(i64::MAX))
        .select()
        .await?
        .iter()
        .map(|row| {
            Ok(Changed {
                task: row.try_get(0)?,
                revision: row.try_get(1)?,
                matters: row.try_get(2)?,
                sent: row.try_get(3)?,
            })
        })
        .collect::<laravel::Result<Vec<_>>>()?;
    let last = changed.len() < PAGE;
    let ids: Vec<i64> = changed
        .iter()
        .filter(|one| one.matters)
        .map(|one| one.task)
        .collect();
    let mut facts = if ids.is_empty() {
        HashMap::new()
    } else {
        facts(db, &ids).await?
    };
    let mut page = Changes {
        format: FORMAT,
        epoch: head.epoch,
        copy,
        start,
        after,
        upto: after,
        at: now,
        tasks: Vec::new(),
    };
    let mut bytes = 0;
    let mut whole = true;
    for Changed {
        task,
        revision,
        sent,
        ..
    } in changed
    {
        let facts = facts.remove(&task).filter(|facts| facts.matter(since));
        bytes += insights::json(&facts)?.len();
        if bytes > BYTES && !page.tasks.is_empty() {
            whole = false;
            break;
        }
        page.upto = revision;
        // The seed never tells of one that it leaves out, as this copy is new.
        if facts.is_some() || (sent && !seeding) {
            page.tasks.push(Change {
                task,
                revision,
                facts,
            });
        }
    }
    if last && whole {
        page.upto = end;
    }
    let sent = page.tasks.iter().filter(|change| change.facts.is_some());
    sending(db, &sent.map(|change| change.task).collect::<Vec<_>>()).await?;
    Ok(page)
}

/// One row of [`SEED`] or [`CHANGED`].
struct Changed {
    task: i64,
    revision: u64,
    /// Whether its facts are worth a read.
    matters: bool,
    /// Whether a copy can have it.
    sent: bool,
}

/// The Unix milliseconds of a stored time, as SQL.
macro_rules! ms {
    ($time:literal) => {
        concat!(
            "CAST(round(unixepoch(",
            $time,
            ", 'subsec') * 1000) AS INTEGER)"
        )
    };
}

/// A condition as JSON.
macro_rules! is {
    ($condition:literal) => {
        concat!("json(iif(", $condition, ", 'true', 'false'))")
    };
}

/// The review verdict of a handoff `h`; a review that could not be done says `blocked`.
macro_rules! verdict {
    () => {
        "coalesce(json_extract(h.receipt, '$.verdict'), '')"
    };
}

/// The facts of the top-level tasks among `ids`, by the indexes on their IDs.
///
/// The last column has the usage of each agent as Conn reported it: of every conversation it ran, each once, or its own row's
/// when none was kept. Only the sums of it leave the Hub.
const FACTS: &str = concat!(
    "SELECT json_object(
        'id', t.id, 'project_id', t.project_id, 'status', t.status, 'manual', ", is!("t.task_mode = 'manual'"), ",
        'created', ", ms!("t.created_at"), ", 'updated', ", ms!("t.updated_at"), ", 'ready', ", ms!("t.ready_at"), ",
        'started', ", ms!("t.started_at"), ", 'ended', ", ms!("t.ended_at"), ", 'merged', ", ms!("t.merged_at"), ",
        'deployed', ", ms!("t.deployed_at"), ", 'deploy_outcome', t.deploy_outcome,
        'queued', ", ms!("t.todo_since"), ", 'blocked_ms', t.blocked_wait_ms, 'blocked_until', ", ms!("t.blocked_wait_at"), ",
        'attention', t.attention_reason, 'refusal', t.admission_refusal, 'tracked', ", is!("t.track_touchless = 1"), ",
        'external_commit', ", is!("t.external_commit = 1"), ", 'external_touch', ", is!("t.external_touch = 1"), ",
        'operated', (SELECT max(", ms!("v.created_at"), ") FROM activities v
                     WHERE v.target_type = 'task' AND v.target_id = CAST(t.id AS TEXT)
                       AND v.command IN (SELECT value FROM json_each(?2))
                       AND v.method <> 'SYSTEM' AND v.http_status BETWEEN 200 AND 299),
        'maintenance', ", is!("EXISTS (SELECT 1 FROM task_maintenance_round_tasks r
                                       WHERE r.task_id = t.id AND r.project_id = t.project_id)
                               OR EXISTS (SELECT 1 FROM task_main_repairs r
                                          WHERE r.project_id = t.project_id AND r.task_id = t.id)"), ",
        'changes_requested', ", is!("EXISTS (SELECT 1 FROM task_handoffs h
                                             WHERE h.task_id = t.id AND h.kind = 'review'
                                               AND json_extract(h.receipt, '$.verdict') = 'changes_requested')
                                     OR EXISTS (SELECT 1 FROM task_feedback_fixups f
                                                WHERE f.task_id = t.id AND f.source LIKE 'review:%')
                                     OR EXISTS (SELECT 1 FROM task_corrections c WHERE c.task_id = t.id)"), ",
        'reviews', json((SELECT json_group_array(", ms!("h.created_at"), ") FROM task_handoffs h
                         WHERE h.task_id = t.id AND h.kind = 'review' AND ", verdict!(), " <> 'blocked')),
        'reviewed_subtasks', (SELECT count(DISTINCT h.work_id) FROM task_handoffs h
                              WHERE h.task_id = t.id AND h.kind = 'review' AND ", verdict!(), " <> 'blocked'),
        'check_runs', (SELECT count(*) FROM task_checks c WHERE c.task_id = t.id AND c.status IN ('passed', 'unconfigured', 'failed')),
        'publication', json(iif(p.task_id IS NULL, NULL, json_object(
            'published', ", ms!("p.published_at"), ", 'ready', ", ms!("p.pr_ready_at"), ",
            'enqueued', ", ms!("p.pr_enqueued_at"), ",
            'revisions', (SELECT count(*) FROM task_published_revisions r WHERE r.task_id = t.id)))),
        'flags', json((SELECT json_group_array(json_object(
                           'reason', e.reason, 'at', ", ms!("e.flagged_at"), ", 'cleared', ", is!("e.cleared_at IS NOT NULL"), ",
                           'cause', (SELECT f.reason FROM task_turn_failures f WHERE f.attention_event_id = e.id
                                     ORDER BY f.id DESC LIMIT 1)))
                       FROM task_attention_events e WHERE e.task_id = t.id)),
        'failures', json((SELECT json_group_array(json_object(
                              'id', f.id, 'run_id', iif(f.run_id LIKE ?3 || '%', NULL, f.run_id), 'reason', f.reason,
                              'error_class', f.error_class, 'error_code', f.error_code, 'retries', f.retries,
                              'outcome', f.outcome, 'at', ", ms!("f.failed_at"), ", 'recovered', ", ms!("f.recovered_at"), "))
                          FROM task_turn_failures f WHERE f.task_id = t.id)),
        'interventions', json((SELECT json_group_object(kind, times) FROM (
                                   SELECT v.kind, count(*) AS times FROM task_interventions v
                                   WHERE v.task_id = t.id GROUP BY v.kind))),
        'open_pull', json((SELECT json_object('number', q.number, 'created', ", ms!("q.created_at"), ")
                           FROM projects j
                           JOIN pr_sources s ON s.project_id = j.id
                                AND 'github.com/' || s.repository = j.repository_identity COLLATE NOCASE
                           JOIN pull_requests q ON q.project_id = s.project_id AND q.repository_id = s.repository_id
                                AND q.number = json_extract(p.pull_request, '$.number')
                                AND q.url = json_extract(p.pull_request, '$.url') COLLATE NOCASE
                           WHERE j.id = t.project_id AND q.state = 'open')),
        'red', json((SELECT json_object('pull_request', s.pull_request, 'check', s.failed_check,
                                        'failed_at', s.failed_at, 'at', ", ms!("s.failed_at"), ")
                     FROM task_pull_state s
                     WHERE s.project_id = t.project_id AND s.pull_request = json_extract(p.pull_request, '$.number')
                       AND s.open = 1 AND s.failed_at IS NOT NULL))
     ),
     (SELECT json_group_array(json_array(a.role, a.model, ", is!("a.fixup"), ", json(a.usages)))
      FROM (SELECT g.role, g.model,
                   g.scope_id IN (SELECT f.subtask_id FROM task_feedback_fixups f WHERE f.task_id = t.id) AS fixup,
                   CASE WHEN EXISTS (SELECT 1 FROM task_agent_conversations c WHERE c.agent_id = g.id)
                        THEN (SELECT json_group_array(c.usage) FROM task_agent_conversations c WHERE c.agent_id = g.id)
                        ELSE json_array(g.usage) END AS usages
            FROM task_agents g WHERE g.task_id = t.id ORDER BY g.id) a)
     FROM tasks t LEFT JOIN task_publications p ON p.task_id = t.id
     WHERE t.id IN (SELECT value FROM json_each(?1)) AND t.parent_id IS NULL"
);

/// The facts of each top-level task among `ids` that exists.
async fn facts(db: &Connection, ids: &[i64]) -> laravel::Result<HashMap<i64, Facts>> {
    let unreadable = |error: serde_json::Error| laravel::Error::msg(error.to_string());
    db.query(FACTS)
        .bind_visible(insights::json(&ids)?)
        .bind(insights::json(&OPERATOR_VERBS)?)
        .bind(crate::turn_failures::FLAG)
        .select()
        .await?
        .iter()
        .map(|row| {
            let mut facts: Facts =
                serde_json::from_str(&row.try_get::<String>(0)?).map_err(unreadable)?;
            let agents: Vec<(String, String, bool, Vec<Option<String>>)> =
                serde_json::from_str(&row.try_get::<String>(1)?).map_err(unreadable)?;
            let agent = |(role, model, fixup, usages): (_, _, _, Vec<Option<String>>)| Agent {
                role,
                model,
                fixup,
                usage: usages
                    .iter()
                    .filter_map(|usage| reported(usage.as_deref()?))
                    .collect(),
            };
            facts.agents = agents.into_iter().map(agent).collect();
            Ok((facts.id, facts))
        })
        .collect()
}

/// What Conn reported for one conversation. `None` for a snapshot that says nothing readable.
fn reported(usage: &str) -> Option<Usage> {
    let usage: orbit_proto::conn::Usage = serde_json::from_str(usage).ok()?;
    Some(Usage {
        tokens: insights::reported_tokens(&usage).unwrap_or(0),
        turns: usage.totals.turns,
        missing: usage.turns_without_usage,
    })
}

/// The Projects whose merges are deployed by themselves now: a Hub release deploys the Project, or its live Instance does so
/// automatically. That is its production Instance, or its default when it has none, as releases are followed.
pub(super) async fn deploying(host: &dyn Host, db: &Connection) -> HostResult<BTreeSet<i64>> {
    let mut projects: BTreeSet<i64> = host.hub_release_projects().await?.into_iter().collect();
    projects.extend(automatic(db).await.map_err(crate::database_error)?);
    Ok(projects)
}

async fn automatic(db: &Connection) -> laravel::Result<Vec<i64>> {
    db.query(
        "SELECT i.project_id FROM instances i
         WHERE i.auto_deploy = 1 AND i.status = 'active'
           AND (i.kind = 'production'
                OR (i.name = 'default' AND NOT EXISTS (
                    SELECT 1 FROM instances x WHERE x.project_id = i.project_id AND x.kind = 'production')))",
    )
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

#[cfg(test)]
mod tests;
