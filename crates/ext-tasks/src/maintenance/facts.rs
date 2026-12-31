//! Keeps the node that runs Metrics on the facts that the Tasks report is computed from ([`orbit_proto::task_insights`]).
//!
//! The Hub's records are the history, and each top-level task has the revision of its latest change (`task_fact_revisions`).
//! The node says how far its copy is, and [`step`] sends the tasks that changed after that, in the order of their revisions,
//! one bounded page at a time. So nothing about the node is recorded here: a first copy, what it missed and a Hub that
//! restarted halfway all go on from the node's own cursor. A copy that no page can follow is made anew: one of another epoch,
//! from before the database was restored, or one with a gap that is not repaired by going on.
//!
//! [`tick`] does all of that in the background. A request for the report sends one page at most.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use laravel::db::Connection;
use orbit_extension::{
    Host, HostResult,
    task_insights::{
        Agent, Change, Changes, Cursor, FORMAT, Facts, FactsCall, PAGE, Unavailable, Usage, horizon,
    },
};
use uuid::Uuid;

use super::insights;

/// How often the node is brought up to date without a request.
pub(crate) const PERIOD: std::time::Duration = std::time::Duration::from_secs(30);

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

/// Brings the copy on the Metrics node up to date. Without a node there is nothing to do.
pub(crate) async fn tick() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    let Some(node) = insights::node(&*host).await? else {
        return Ok(());
    };
    let db = host.database()?;
    let mut cursor = host.metrics_task_facts(&node, &FactsCall::Ask).await?;
    while !head(&db)
        .await
        .map_err(crate::database_error)?
        .reached(cursor)
    {
        let next = step(&*host, &db, &node, cursor).await?;
        // It took nothing, so the same page would come again.
        if next == cursor {
            return Err(Unavailable::Node.refusal());
        }
        cursor = next;
    }
    Ok(())
}

/// Sends `node` the page after `cursor`, or the first one of a new copy, and answers how far it is then.
pub(super) async fn step(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    cursor: Cursor,
) -> HostResult<Cursor> {
    let page = page(db, cursor, Utc::now())
        .await
        .map_err(crate::database_error)?;
    host.metrics_task_facts(node, &FactsCall::Apply(page)).await
}

/// The page after `cursor` at `now`. Any later change of a task in it has a later revision, so it comes again.
pub(super) async fn page(
    db: &Connection,
    cursor: Cursor,
    now: DateTime<Utc>,
) -> laravel::Result<Changes> {
    let head = head(db).await?;
    let fresh = !head.follows(cursor);
    let after = if fresh { 0 } else { cursor.revision };
    let limit = i64::try_from(PAGE).unwrap_or(i64::MAX);
    let changed = db
        .query("SELECT task_id, revision FROM task_fact_revisions WHERE revision > ?1 ORDER BY revision LIMIT ?2")
        .bind(i64::try_from(after).unwrap_or(i64::MAX))
        .bind(limit)
        .select()
        .await?
        .iter()
        .map(|row| Ok((row.try_get::<i64>(0)?, row.try_get::<u64>(1)?)))
        .collect::<laravel::Result<Vec<_>>>()?;
    let last = changed.len() < PAGE;
    let ids: Vec<i64> = changed.iter().map(|(task, _)| *task).collect();
    let mut facts = facts(db, &ids).await?;
    let since = horizon(now);
    let mut page = Changes {
        format: FORMAT,
        epoch: head.epoch,
        fresh,
        after,
        upto: after,
        at: now,
        tasks: Vec::new(),
    };
    let mut bytes = 0;
    for (task, revision) in changed {
        let facts = facts.remove(&task).filter(|facts| facts.matter(since));
        bytes += insights::json(&facts)?.len();
        if bytes > BYTES && !page.tasks.is_empty() {
            return Ok(page);
        }
        page.upto = revision;
        page.tasks.push(Change {
            task,
            revision,
            facts,
        });
    }
    if last {
        page.upto = page.upto.max(head.revision);
    }
    Ok(page)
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
        'maintenance', ", is!("EXISTS (SELECT 1 FROM task_maintenance_rounds r, json_each(r.task_ids) j
                                       WHERE r.project_id = t.project_id AND j.type = 'integer' AND j.value = t.id)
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
        'check_runs', (SELECT count(*) FROM task_checks c WHERE c.task_id = t.id AND c.status IN ('passed', 'failed')),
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
        .bind(insights::json(&ids)?)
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
