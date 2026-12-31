//! A generated task history around one fixed moment, for the comparison of the report with recorded answers.
//!
//! It holds what each number depends on, in every combination that the generator meets: ends and merges on both sides of
//! every window and week, deploys, reviews, checks, partial usage, waits, flags, failed runs, interventions and open
//! pull requests. The same seed always makes the same history.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;

use crate::store::{sql, ts};

/// The moment every recorded answer is for: a Saturday, in the middle of every bucket.
pub(crate) const NOW: &str = "2026-12-26T10:42:05.500Z";

/// The Projects that a Hub release deploys.
pub(crate) const RELEASED: [i64; 1] = [3];

pub(crate) fn now() -> DateTime<Utc> {
    NOW.parse().unwrap()
}

/// A linear congruential generator, so that a history needs no dependency and never changes.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % limit
    }

    fn one_in(&mut self, limit: u64) -> bool {
        self.below(limit) == 0
    }

    fn number(&mut self, limit: u64) -> i64 {
        i64::try_from(self.below(limit)).unwrap()
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[usize::try_from(self.below(of.len().try_into().unwrap())).unwrap()]
    }
}

async fn run(statement: &'static str, values: serde_json::Value) {
    sql(statement)
        .unwrap()
        .bind(values.to_string())
        .statement()
        .await
        .unwrap_or_else(|error| panic!("{statement}\n{values}\n{error}"));
}

fn usage(tokens: u64, turns: u64, missing: u64) -> String {
    json!({
        "threadId": "thread",
        "totals": {"inputTokens": tokens, "cachedInputTokens": 0, "cacheCreationTokens": 0, "outputTokens": 20,
                   "reasoningTokens": 5, "otherInputTokens": 6, "otherOutputTokens": 4, "turns": turns},
        "models": [], "turnsWithoutUsage": missing, "costUsd": null, "costSource": "unreported"
    })
    .to_string()
}

/// Writes the history of `tasks` tasks that `seed` makes.
pub(crate) async fn seed(seed: u64, tasks: i64) {
    let mut dice = Dice(seed);
    for (id, name) in [(1, "alpha"), (2, "beta"), (3, "hub")] {
        run(
            "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
             SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 1, ?1 ->> 1, 'github_app', 'github.com/acme/' || (?1 ->> 1)",
            json!([id, name]),
        )
        .await;
        run(
            "INSERT INTO pr_sources (project_id, repository_id, repository) SELECT ?1 ->> 0, 100 + (?1 ->> 0), 'Acme/' || (?1 ->> 1)",
            json!([id, name]),
        )
        .await;
    }
    // Alpha's default deploys by itself. Beta has a production Instance that does not, so its default counts for nothing.
    for (project, name, kind, auto) in [
        (1, "default", "development", 1),
        (2, "production", "production", 0),
        (2, "default", "development", 1),
    ] {
        run(
            "INSERT INTO instances (project_id, name, kind, auto_deploy) SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, ?1 ->> 3",
            json!([project, name, kind, auto]),
        )
        .await;
    }
    let mut maintained = [Vec::new(), Vec::new(), Vec::new()];
    for id in 1..=tasks {
        task(&mut dice, id, &mut maintained).await;
    }
    for (index, ids) in maintained.iter().enumerate() {
        run(
            "INSERT INTO task_maintenance_rounds (project_id, week, task_ids) SELECT ?1 ->> 0, '2026-W50', ?1 ->> 1",
            json!([index + 1, json!(ids).to_string()]),
        )
        .await;
    }
}

/// How long ago something was, in milliseconds: often within the short periods, and up to twenty weeks.
fn ago(dice: &mut Dice) -> TimeDelta {
    const HOUR: u64 = 3_600_000;
    let reach = dice.pick(&[
        HOUR,
        6 * HOUR,
        48 * HOUR,
        14 * 24 * HOUR,
        60 * 24 * HOUR,
        140 * 24 * HOUR,
    ]);
    TimeDelta::milliseconds(dice.number(reach))
}

async fn task(dice: &mut Dice, id: i64, maintained: &mut [Vec<serde_json::Value>; 3]) {
    let now = now();
    let project = 1 + dice.number(3);
    let status = dice.pick(&[
        "completed",
        "completed",
        "completed",
        "failed",
        "cancelled",
        "waiting_for_review",
        "running",
        "todo",
        "backlog",
    ]);
    let ended = matches!(status, "completed" | "failed" | "cancelled").then(|| now - ago(dice));
    let started = (status != "backlog" && !dice.one_in(8))
        .then(|| ended.unwrap_or(now) - TimeDelta::milliseconds(dice.number(400_000_000)));
    let ready = (!dice.one_in(6)).then(|| {
        started.unwrap_or(now - ago(dice)) - TimeDelta::milliseconds(dice.number(90_000_000))
    });
    // A merge can come long before or after the end, and without one.
    let merged = match status {
        "completed" if !dice.one_in(4) => {
            let end = ended.unwrap();
            Some(if dice.one_in(4) {
                end - ago(dice)
            } else {
                end + TimeDelta::milliseconds(dice.number(60_000))
            })
        }
        "waiting_for_review" if dice.one_in(3) => Some(now - ago(dice)),
        "cancelled" if dice.one_in(5) => Some(now - ago(dice)),
        _ => None,
    };
    let verified = merged
        .filter(|_| dice.one_in(3))
        .map(|at| at + TimeDelta::milliseconds(dice.number(9_000_000)));
    let outcome = if verified.is_some() {
        Some("verified")
    } else {
        dice.pick(&[
            None,
            None,
            Some("failed"),
            Some("rolled_back"),
            Some("untracked"),
        ])
    };
    let queued = started
        .filter(|_| !dice.one_in(3))
        .map(|at| at - TimeDelta::milliseconds(dice.number(50_000_000)));
    let blocked = queued.map(|at| {
        dice.number(u64::try_from((started.unwrap() - at).num_milliseconds()).unwrap() + 2) - 1
    });
    let counted = if dice.one_in(6) { queued } else { started };
    let created = ready.or(started).unwrap_or(now - ago(dice)) - TimeDelta::minutes(5);
    let refusal = dice.pick(&[
        None,
        None,
        Some("tasks.pr_merge.not_ready"),
        Some("tasks.pr_merge.ci_not_green"),
    ]);
    let manual = dice.one_in(3).then_some("interactive");
    run(
        "INSERT INTO tasks (id, project_id, number, title, brief, status, ready_at, started_at, ended_at, merged_at,
             deployed_at, deploy_outcome, todo_since, blocked_wait_ms, blocked_wait_at, created_at, updated_at,
             admission_refusal, mode, track_touchless, external_commit, external_touch)
         SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 0, 'secret title', 'secret brief', ?1 ->> 2, ?1 ->> 3, ?1 ->> 4, ?1 ->> 5, ?1 ->> 6,
             ?1 ->> 7, ?1 ->> 8, ?1 ->> 9, ?1 ->> 10, ?1 ->> 11, ?1 ->> 12, ?1 ->> 13, ?1 ->> 14, ?1 ->> 15, ?1 ->> 16,
             ?1 ->> 17, ?1 ->> 18",
        json!([
            id, project, status, ready.map(ts), started.map(ts), ended.map(ts), merged.map(ts), verified.map(ts), outcome,
            queued.map(ts), blocked, counted.map(ts), ts(created), ts(now - ago(dice).min(TimeDelta::hours(3))), refusal, manual,
            i64::from(!dice.one_in(5)), i64::from(dice.one_in(8)), i64::from(dice.one_in(8))
        ]),
    )
    .await;
    run(
        "INSERT INTO tasks (id, project_id, parent_id, position, title, brief, status, created_at, updated_at, ended_at)
         SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, 1, 'part', 'part', 'completed', ?1 ->> 3, ?1 ->> 3, ?1 ->> 3",
        json!([1_000_000 + id, project, id, ts(created)]),
    )
    .await;
    if dice.one_in(6) {
        let list = &mut maintained[usize::try_from(project - 1).unwrap()];
        list.push(if dice.one_in(4) {
            json!(id.to_string())
        } else {
            json!(id)
        });
    }
    if dice.one_in(10) {
        run(
            "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
             SELECT ?1 ->> 0, 'main', 'base', 'check-' || (?1 ->> 1), ?1 ->> 1, ?1 ->> 2",
            json!([project, id, ts(created)]),
        )
        .await;
    }
    work(dice, id, ready.unwrap_or(created), created).await;
    pull_request(dice, id, project, merged.unwrap_or(now)).await;
    trouble(dice, id).await;
}

/// The agents of task `id`, their usage, its reviews, checks and the verbs of operators.
async fn work(dice: &mut Dice, id: i64, ready: DateTime<Utc>, created: DateTime<Utc>) {
    let part = 1_000_000 + id;
    for (index, role) in ["reviewer", "implementer", "implementer"]
        .iter()
        .enumerate()
        .skip(dice.below(3).try_into().unwrap())
    {
        let agent = id * 10 + i64::try_from(index).unwrap();
        let reported = |dice: &mut Dice| match dice.below(6) {
            0 => None,
            1 => Some(usage(dice.below(90_000), 2, 1)),
            2 => Some(usage(0, 0, 0)),
            _ => Some(usage(dice.below(900_000), 1 + dice.below(4), 0)),
        };
        let own = reported(dice);
        run(
            "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at, usage)
             SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, ?1 ->> 3, 'per_subtask', 'codex', ?1 ->> 4, 'high', 'done', ?1 ->> 5, ?1 ->> 6",
            json!([agent, id, if index == 2 { part } else { id }, role, dice.pick(&["sol", "opus", "astra"]), ts(created), own]),
        )
        .await;
        for thread in 0..dice.below(3) {
            let kept = reported(dice);
            run(
                "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model, usage)
                 SELECT ?1 ->> 0, 'env', 'thread-' || (?1 ->> 1), 'codex', 'sol', ?1 ->> 2",
                json!([agent, thread, kept]),
            )
            .await;
        }
        for round in 0..dice.below(4) {
            let receipt = dice.pick(&[
                "{}",
                r#"{"verdict":"approved"}"#,
                r#"{"verdict":"changes_requested"}"#,
                r#"{"verdict":"blocked"}"#,
            ]);
            run(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, ?1 ->> 3, ?1 ->> 4, 'commit', ?1 ->> 5, ?1 ->> 6",
                json!([id, if dice.one_in(2) { id } else { part }, agent, round, dice.pick(&["review", "review", "delivery"]), receipt,
                       ts(ready + TimeDelta::minutes(dice.number(600)))]),
            )
            .await;
        }
    }
    for check in 0..dice.below(5) {
        run(
            "INSERT INTO task_checks (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, safe_summary, created_at)
             SELECT ?1 ->> 0, ?1 ->> 0, 1, 'op-' || (?1 ->> 0) || '-' || (?1 ->> 1), 'command', 'commit', ?1 ->> 2, 's', ?1 ->> 3",
            json!([id, check, dice.pick(&["passed", "failed", "error", "refused"]), ts(created)]),
        )
        .await;
    }
    if dice.one_in(4) {
        run(
            "INSERT INTO task_feedback_fixups (task_id, source, subtask_id) SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2",
            json!([id, dice.pick(&["review:1", "ci:1"]), part]),
        )
        .await;
    }
    if dice.one_in(3) {
        // Up to the very millisecond the task was ready.
        let at = ready + TimeDelta::milliseconds(dice.number(3) - 1);
        run(
            "INSERT INTO activities (command, method, http_status, target_type, target_id, created_at)
             SELECT ?1 ->> 1, ?1 ->> 2, ?1 ->> 3, 'task', CAST(?1 ->> 0 AS TEXT), ?1 ->> 4",
            json!([id, dice.pick(&["task:start", "task:wake", "task:update"]), dice.pick(&["POST", "POST", "SYSTEM"]),
                   dice.pick(&[202, 202, 409]), ts(at)]),
        )
        .await;
    }
    let kinds = ["turn", "override"].into_iter();
    for kind in kinds.take(dice.below(3).try_into().unwrap()) {
        run(
            "INSERT INTO task_interventions (task_id, kind, created_at) SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2",
            json!([id, kind, ts(created)]),
        )
        .await;
    }
}

async fn pull_request(dice: &mut Dice, id: i64, project: i64, merged: DateTime<Utc>) {
    if dice.one_in(4) {
        return;
    }
    let published = merged - TimeDelta::milliseconds(dice.number(300_000_000));
    let ready =
        (!dice.one_in(3)).then(|| published + TimeDelta::milliseconds(dice.number(40_000_000)));
    let queued = ready
        .filter(|_| !dice.one_in(3))
        .map(|at| at + TimeDelta::milliseconds(dice.number(20_000_000)));
    let url = format!(
        "https://github.com/acme/{}/pull/{id}",
        ["alpha", "beta", "hub"][usize::try_from(project - 1).unwrap()]
    );
    run(
        "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at, pr_enqueued_at)
         SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, ?1 ->> 3, ?1 ->> 4",
        json!([id, json!({"number": id, "url": url, "commit": "a".repeat(40)}).to_string(),
               (!dice.one_in(8)).then(|| ts(published)), ready.map(ts), queued.map(ts)]),
    )
    .await;
    for revision in 0..dice.below(4) {
        run(
            "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
             SELECT ?1 ->> 0, 'commit-' || (?1 ->> 1), ?1 ->> 0, ?1 ->> 2, ?1 ->> 3",
            json!([id, revision, url, ts(published)]),
        )
        .await;
    }
    if !dice.one_in(3) {
        run(
            "INSERT INTO pull_requests (project_id, repository_id, number, url, state, created_at)
             SELECT ?1 ->> 0, 100 + (?1 ->> 0), ?1 ->> 1, ?1 ->> 2, ?1 ->> 3, ?1 ->> 4",
            json!([
                project,
                id,
                url.to_uppercase(),
                dice.pick(&["open", "open", "closed", "merged"]),
                ts(now() - ago(dice))
            ]),
        )
        .await;
    }
    if dice.one_in(3) {
        run(
            "INSERT INTO task_pull_state (project_id, pull_request, failed_sha, failed_check, failed_at, open)
             SELECT ?1 ->> 0, ?1 ->> 1, 'head', ?1 ->> 2, ?1 ->> 3, ?1 ->> 4",
            json!([project, id, dice.pick(&[None, Some("test"), Some("build")]), (!dice.one_in(4)).then(|| ts(now() - ago(dice))),
                   i64::from(!dice.one_in(4))]),
        )
        .await;
    }
    if dice.one_in(8) {
        run(
            "INSERT INTO task_corrections (task_id, round, request_id, feedback, feedback_sha256, prior_candidate_commit, operation_id, created_at)
             SELECT ?1 ->> 0, 1, 'r', 'secret feedback', 'digest', 'commit', 'op', ?1 ->> 1",
            json!([id, ts(published)]),
        )
        .await;
    }
}

/// The attention flags of task `id` and its failed runs.
async fn trouble(dice: &mut Dice, id: i64) {
    for index in 0..dice.below(4) {
        let index = i64::try_from(index).unwrap();
        let event = id * 10 + index;
        let at = now() - ago(dice);
        let reason = dice.pick(&[
            "turn_failed",
            "turn_failed",
            "check_failed",
            "review_blocked",
        ]);
        run(
            "INSERT INTO task_attention_events (id, task_id, reason, message, flagged_at, cleared_at)
             SELECT ?1 ->> 0, ?1 ->> 1, ?1 ->> 2, 'secret message', ?1 ->> 3, ?1 ->> 4",
            json!([event, id, reason, ts(at), dice.one_in(2).then(|| ts(at + TimeDelta::minutes(9)))]),
        )
        .await;
        if dice.one_in(3) {
            continue;
        }
        let named = reason == "turn_failed" && !dice.one_in(3);
        let run_id = if named && dice.one_in(3) {
            format!("flag:{event}")
        } else {
            format!("run:{event}")
        };
        run(
            "INSERT INTO task_turn_failures (id, task_id, agent_id, run_id, reason, error_class, error_code, retries, outcome,
                 failed_at, recovered_at, attention_event_id)
             SELECT ?1 ->> 0, ?1 ->> 1, 1, ?1 ->> 2, ?1 ->> 3, ?1 ->> 4, ?1 ->> 5, ?1 ->> 6, ?1 ->> 7, ?1 ->> 8, ?1 ->> 9, ?1 ->> 10",
            json!([event, id, run_id, dice.pick(&["rate_limited", "server_error", "transport_lost", "a_later_reason"]),
                   dice.pick(&[None, Some("usage_limit")]), dice.pick(&[None, Some("api_error_429")]), dice.below(4),
                   dice.pick(&["observed", "waiting", "retried", "retried", "stopped", "settled"]), ts(at),
                   dice.one_in(3).then(|| ts(at + TimeDelta::milliseconds(dice.number(9_000_000)))), named.then_some(event)]),
        )
        .await;
    }
}
