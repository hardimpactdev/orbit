//! What a board card shows of a task beyond its own columns, read once for a whole page. The full list, the summary
//! list and the task read all show it through [`Card::show`], so they agree.

use std::collections::HashMap;

use orbit_extension::{
    TaskPullRequest,
    task_pull_requests::{PublishingTask, PullRequestRef},
};
use orbit_proto::conn::{LineDiff, Usage};
use serde::Serialize;
use serde_json::{Value, json};

use super::{Result, Row, sql};
use crate::maintenance::insights::reported_tokens;

/// A value nothing recorded is `None` and shows as null, never as 0.
#[derive(Debug, Default)]
pub(crate) struct Card {
    /// The task's published pull request.
    pub pull: Option<TaskPullRequest>,
    observed: Option<Observed>,
    tokens: Option<u64>,
    /// The checkout's changed lines at the implementer's last reading.
    workspace: Option<Lines>,
    objectives: Option<Objectives>,
}

/// The Hub's last observation of the linked pull request, which can lag behind GitHub.
#[derive(Debug)]
struct Observed {
    state: String,
    checks: Option<String>,
    lines: Lines,
    is_draft: bool,
    /// `None` while unknown: never read, or the last read could not tell.
    in_merge_queue: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) struct Lines {
    additions: u64,
    deletions: u64,
}

#[derive(Debug)]
struct Objectives {
    checked: i64,
    total: i64,
}

/// The cards of the tasks in the JSON list `ids`, in a fixed number of queries. A task nothing was recorded for has no entry.
pub(super) async fn load(ids: &str) -> Result<HashMap<i64, Card>> {
    let mut cards: HashMap<i64, Card> = HashMap::new();

    // The link names its repository only in its URL, so the observed row must have the same URL. The observed source
    // must also still be the Project's repository: after a switch it names the old one until the next observation.
    // A failed queue read keeps the stored membership, and the card has no notice for it. So it is unknown here under the
    // same rule as the Hub's `queue_error`: the row's own error, or a later list that GitHub refused as a whole.
    let rows = sql(
        "SELECT l.task_id, l.pull_request, p.state, p.checks_state, p.additions, p.deletions, p.is_draft,
                CASE WHEN COALESCE(p.merge_queue_error, CASE WHEN s.merge_queue_refused_at > p.synced_at
                          THEN s.merge_queue_error END) IS NULL THEN p.in_merge_queue END
         FROM task_publications l
         JOIN tasks t ON t.id = l.task_id
         JOIN projects j ON j.id = t.project_id
         LEFT JOIN pr_sources s ON s.project_id = j.id
              AND 'github.com/' || s.repository = j.repository_identity COLLATE NOCASE
         LEFT JOIN pull_requests p ON p.project_id = s.project_id AND p.repository_id = s.repository_id
              AND p.number = json_extract(l.pull_request, '$.number')
              AND p.url = json_extract(l.pull_request, '$.url') COLLATE NOCASE
         WHERE l.task_id IN (SELECT value FROM json_each(?1))",
    )?
    .bind(ids)
    .select()
    .await?;
    for row in rows {
        let card = cards.entry(row.try_get(0)?).or_default();
        card.pull = Some(
            serde_json::from_str(&row.try_get::<String>(1)?)
                .map_err(|_| laravel::Error::msg("Invalid task publication"))?,
        );
        if let Some(state) = row.try_get::<Option<String>>(2)? {
            card.observed = Some(Observed {
                state,
                checks: row.try_get(3)?,
                lines: Lines {
                    additions: row.try_get(4)?,
                    deletions: row.try_get(5)?,
                },
                is_draft: row.try_get(6)?,
                in_merge_queue: row.try_get(7)?,
            });
        }
    }

    // As task insights counts: every conversation of an agent, or its own row's metrics when it kept none. The agents
    // share the task's checkout, so its lines are the newest reading's, never a sum. A reviewer changes none.
    let rows = sql(
        "SELECT a.task_id, CASE WHEN c.id IS NULL THEN a.usage ELSE c.usage END,
                CASE WHEN a.role = 'reviewer' THEN NULL WHEN c.id IS NULL THEN a.line_diff ELSE c.line_diff END
         FROM task_agents a LEFT JOIN task_agent_conversations c ON c.agent_id = a.id
         WHERE a.task_id IN (SELECT value FROM json_each(?1))
         ORDER BY c.metrics_updated_at, c.id, a.id",
    )?
    .bind(ids)
    .select()
    .await?;
    for row in rows {
        let card = cards.entry(row.try_get(0)?).or_default();
        let usage: Option<String> = row.try_get(1)?;
        add_tokens(&mut card.tokens, usage.as_deref());
        let diff: Option<String> = row.try_get(2)?;
        if let Some(diff) = diff.and_then(|text| serde_json::from_str::<LineDiff>(&text).ok()) {
            card.workspace = Some(Lines {
                additions: diff.additions,
                deletions: diff.deletions,
            });
        }
    }

    // Counted here because the summary does not fetch an ended task's objectives.
    let rows = sql(
        "SELECT t.id, count(*) FILTER (WHERE json_extract(o.value, '$.checked')), count(*)
         FROM tasks t, json_each(t.objectives) o
         WHERE t.id IN (SELECT value FROM json_each(?1)) GROUP BY t.id",
    )?
    .bind(ids)
    .select()
    .await?;
    for row in rows {
        cards.entry(row.try_get(0)?).or_default().objectives = Some(Objectives {
            checked: row.try_get(1)?,
            total: row.try_get(2)?,
        });
    }
    Ok(cards)
}

/// The tokens and changed lines the card of `task` shows now.
pub(crate) async fn metrics(task: i64) -> Result<(Option<u64>, Option<Lines>)> {
    let card = load(&format!("[{task}]")).await?.remove(&task);
    Ok(card.map_or((None, None), |card| (card.tokens, card.lines())))
}

/// Adds one recorded usage to a task's tokens. Unknown usage adds nothing, so they stay `None` until something is known.
fn add_tokens(tokens: &mut Option<u64>, usage: Option<&str>) {
    let usage = usage.and_then(|text| serde_json::from_str::<Usage>(text).ok());
    if let Some(known) = usage.as_ref().and_then(reported_tokens) {
        *tokens.get_or_insert(0) += known;
    }
}

/// [`orbit_extension::task_pull_requests::TaskPullRequests::published_by`], with the tokens [`load`] sums. The extension's
/// switch is part of the one query.
pub(crate) async fn published_by(pulls: &[PullRequestRef]) -> Result<Vec<Option<PublishingTask>>> {
    let mut tasks = vec![None; pulls.len()];
    if pulls.is_empty() {
        return Ok(tasks);
    }
    let wanted = serde_json::to_string(pulls)
        .map_err(|error| laravel::Error::msg(format!("encode pull requests: {error}")))?;
    let rows = sql(
        // Each publication's link is read once, not once for every listed pull request.
        "WITH wanted AS MATERIALIZED (
             SELECT key AS place, json_extract(value, '$.project') AS project_id,
                    lower(json_extract(value, '$.url')) AS url
             FROM json_each(?1)
         ), links AS MATERIALIZED (
             SELECT t.id AS task_id, t.project_id, lower(json_extract(l.pull_request, '$.url')) AS url
             FROM task_publications l JOIN tasks t ON t.id = l.task_id
             WHERE t.number IS NOT NULL AND t.project_id IN (SELECT project_id FROM wanted)
                   AND EXISTS (SELECT 1 FROM extension_switches WHERE slug = ?2)
         ), published AS (
             SELECT w.place, max(l.task_id) AS task_id
             FROM wanted w JOIN links l ON l.project_id = w.project_id AND l.url = w.url
             GROUP BY w.place
         )
         SELECT p.place, t.id, t.number, j.code, CASE WHEN c.id IS NULL THEN a.usage ELSE c.usage END
         FROM published p
         JOIN tasks t ON t.id = p.task_id
         JOIN projects j ON j.id = t.project_id
         LEFT JOIN task_agents a ON a.task_id = t.id
         LEFT JOIN task_agent_conversations c ON c.agent_id = a.id",
    )?
    .bind(&wanted)
    .bind(crate::SLUG)
    .select()
    .await?;
    for row in rows {
        let place = usize::try_from(row.try_get::<i64>(0)?).unwrap_or(usize::MAX);
        let Some(task) = tasks.get_mut(place) else {
            continue;
        };
        let task = task.get_or_insert(PublishingTask {
            id: row.try_get(1)?,
            number: row.try_get(2)?,
            project_code: row.try_get(3)?,
            tokens: None,
        });
        add_tokens(
            &mut task.tokens,
            row.try_get::<Option<String>>(4)?.as_deref(),
        );
    }
    Ok(tasks)
}

impl Card {
    /// The changed lines of the observed pull request, else the checkout's while it changed any.
    fn lines(&self) -> Option<Lines> {
        self.observed.as_ref().map(|o| o.lines).or(self
            .workspace
            .filter(|lines| lines.additions > 0 || lines.deletions > 0))
    }

    /// Adds the card's fields to `view`, the JSON of `task`.
    pub(crate) fn show(&self, task: &Row, view: &mut Value) {
        let observed = self.observed.as_ref();
        view["number"] = json!(task.number);
        view["todo_since"] = json!(task.todo_since);
        view["merged_at"] = json!(task.merged_at);
        view["tokens"] = json!(self.tokens);
        view["line_diff"] = json!(self.lines());
        view["objective_counts"] = json!(
            self.objectives
                .as_ref()
                .map(|o| json!({"checked": o.checked, "total": o.total}))
        );
        view["pull_request"] = json!(self.pull);
        if self.pull.is_some() {
            // The recorded merge can be ahead of the last observation.
            let state = if task.merged_at.is_some() {
                Some("merged")
            } else {
                observed.map(|o| o.state.as_str())
            };
            // An ended pull request is no draft and waits in no queue, whatever its row still says.
            let (is_draft, in_merge_queue) = match state {
                None => (None, None),
                Some("open") => (
                    observed.map(|o| o.is_draft),
                    observed.and_then(|o| o.in_merge_queue),
                ),
                Some(_) => (Some(false), Some(false)),
            };
            view["pull_request"]["state"] = json!(state);
            view["pull_request"]["is_draft"] = json!(is_draft);
            view["pull_request"]["in_merge_queue"] = json!(in_merge_queue);
            view["pull_request"]["checks"] = json!(observed.and_then(|o| o.checks.as_ref()));
        }
    }
}
