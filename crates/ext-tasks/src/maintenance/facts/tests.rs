use std::fmt::Write as _;

use chrono::TimeDelta;
use orbit_agent::task_insights::Store;
use orbit_extension::task_insights::{Period, Query, Reply, Report, RollingReply};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::*;
use crate::maintenance::insights::fixture;

/// What the Hub itself answered for the history of seed 1 at [`fixture::NOW`], before the Metrics node computed the report:
/// the digest of each answer by period and Project, one of them whole, and the rolling summary that it scraped.
const RECORDED: &str = include_str!("recorded.json");

/// A copy of the facts as the Metrics node has it.
struct Node {
    folder: tempfile::TempDir,
    store: Store,
    now: DateTime<Utc>,
    /// The pages that it got.
    pages: std::sync::Mutex<Vec<Changes>>,
}

impl Node {
    fn new(now: DateTime<Utc>) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().join("facts"));
        Self {
            folder,
            store,
            now,
            pages: std::sync::Mutex::default(),
        }
    }

    fn restart(&mut self) {
        self.store = Store::at(self.folder.path().join("facts"));
    }

    fn cursor(&self) -> Cursor {
        self.store.sync(FactsCall::Ask).unwrap()
    }

    /// Sends the page after the node's cursor.
    async fn step(&self) -> Changes {
        let db = laravel::db::default_connection().unwrap();
        let page = page(&db, self.cursor(), self.now).await.unwrap();
        assert!(page.tasks.len() <= PAGE);
        // As it travels.
        let page: Changes = serde_json::from_str(&insights::json(&page).unwrap()).unwrap();
        self.store.sync(FactsCall::Apply(page.clone())).unwrap();
        self.pages.lock().unwrap().push(page.clone());
        page
    }

    /// Sends every page there is after the node's cursor, and answers how many tasks each had.
    async fn follow(&self) -> Vec<usize> {
        let db = laravel::db::default_connection().unwrap();
        let mut sent = Vec::new();
        while !head(&db).await.unwrap().reached(self.cursor()) {
            sent.push(self.step().await.tasks.len());
        }
        sent
    }

    /// The report of what is on record now, which the node has to be up to date for.
    async fn report(&self, project_id: Option<i64>, period: Period) -> Report {
        let db = laravel::db::default_connection().unwrap();
        let head = head(&db).await.unwrap();
        let mut deploying: BTreeSet<i64> = fixture::RELEASED.into();
        deploying.extend(automatic(&db).await.unwrap());
        let query = Query {
            project_id,
            period,
            now: self.now,
            epoch: head.epoch,
            revision: head.revision,
            deploying,
        };
        match self.store.answer(&query).unwrap() {
            Reply::Report(report) => {
                assert!(report.answers(&query));
                *report
            }
            Reply::Behind(cursor) => panic!("behind at {cursor:?}"),
        }
    }

    /// The rolling summary at [`fixture::NOW`], as the Hub gets it for a scrape.
    async fn rolling(&self) -> Value {
        let db = laravel::db::default_connection().unwrap();
        let head = head(&db).await.unwrap();
        let query = RollingQuery {
            until: self.now,
            epoch: head.epoch,
            revision: head.revision,
        };
        match self.store.rolling(&query).unwrap() {
            RollingReply::Summary(summary) => serde_json::to_value(summary.projects).unwrap(),
            RollingReply::Behind(cursor) => panic!("behind at {cursor:?}"),
        }
    }

    /// Every answer, by period and Project.
    async fn answers(&self) -> Vec<(String, Value)> {
        let mut answers = Vec::new();
        for name in ["1h", "3h", "6h", "12h", "24h", "7d", "30d"] {
            let period: Period = serde_json::from_value(name.into()).unwrap();
            for project in [None, Some(1), Some(2), Some(3), Some(9)] {
                let of = project.map_or_else(|| "all".to_owned(), |id| id.to_string());
                // As it travels.
                let report = insights::json(&self.report(project, period).await).unwrap();
                answers.push((
                    format!("{name}/{of}"),
                    serde_json::from_str(&report).unwrap(),
                ));
            }
        }
        answers
    }
}

/// The digest of `value`, whatever the order of its keys.
fn digest(value: &Value) -> String {
    fn write(value: &Value, text: &mut String) {
        match value {
            Value::Object(fields) => {
                let mut fields: Vec<_> = fields.iter().collect();
                fields.sort_unstable_by_key(|(name, _)| *name);
                for (name, value) in fields {
                    write!(text, "{name:?}:").unwrap();
                    write(value, text);
                    text.push(',');
                }
                text.push('}');
            }
            Value::Array(items) => {
                for item in items {
                    write(item, text);
                    text.push(',');
                }
                text.push(']');
            }
            other => text.push_str(&other.to_string()),
        }
    }
    let mut text = String::new();
    write(value, &mut text);
    let mut hex = String::new();
    for byte in &Sha256::digest(text)[..8] {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// When `task` merged, in an hour that no other one did.
fn own_hour(task: i64) -> String {
    format!("2026-12-24T{:02}:30:00Z", 9 + task)
}

/// The numbers of the hour in which `task` alone merged.
fn in_own_hour(report: &Report, task: i64) -> &orbit_extension::task_insights::Summary {
    let start = own_hour(task).replace(":30:", ":00:");
    let own = report.hourly.iter().find(|hour| hour.hour == start);
    &own.unwrap().summary
}

async fn run(statement: &'static str) {
    let db = laravel::db::default_connection().unwrap();
    let done = db.query(statement).statement().await;
    done.unwrap_or_else(|error| panic!("{statement}: {error}"));
}

/// The old answers and the new ones are the same number for number: both windows, every bucket and week, medians, shares,
/// cohorts, waits, open work, flags, failed runs and interventions, for each Project, all of them and one that has none.
#[laravel::test(app = crate::tests::app)]
async fn tasks_insights_from_the_metrics_node_equal_the_recorded_answers(
    _app: laravel::Application,
) {
    fixture::seed(1, 220).await;
    let mut node = Node::new(fixture::now());
    let recorded: Value = serde_json::from_str(RECORDED).unwrap();
    let same = |answers: Vec<(String, Value)>| {
        let whole = answers.iter().find(|(name, _)| name == "24h/1").unwrap();
        assert_eq!(whole.1, recorded["24h/1"]);
        let digests: serde_json::Map<String, Value> = answers
            .iter()
            .map(|(name, answer)| (name.clone(), digest(answer).into()))
            .collect();
        assert_eq!(Value::Object(digests), recorded["digests"]);
    };
    // The window of a scrape is no period of the report: the SQL that the Hub scraped before answered this for it.
    let same_rolling = |answer: Value| assert_eq!(answer, recorded["rolling"]);
    // More than one page, and each task that matters once.
    let sent = node.follow().await;
    assert_eq!(sent.len(), 2);
    let pages = node.pages.lock().unwrap().clone();
    let tasks: BTreeSet<i64> = pages
        .iter()
        .flat_map(|page| &page.tasks)
        .map(|one| one.task)
        .collect();
    assert_eq!(tasks.len(), sent.iter().sum::<usize>());
    assert!(
        pages
            .iter()
            .flat_map(|page| &page.tasks)
            .all(|one| one.facts.is_some())
    );
    same(node.answers().await);
    same_rolling(node.rolling().await);

    // Every page again, the first one too, and others that begin anywhere: nothing counts twice.
    let whole = node.cursor();
    for page in pages.iter().chain(pages.iter().rev()) {
        assert_eq!(
            node.store.sync(FactsCall::Apply(page.clone())).unwrap(),
            whole
        );
    }
    let db = laravel::db::default_connection().unwrap();
    for revision in [0, 1, 100] {
        let cursor = Cursor { revision, ..whole };
        let again = page(&db, cursor, node.now).await.unwrap();
        assert!(again.start.is_none() && !again.tasks.is_empty());
        assert_eq!(node.store.sync(FactsCall::Apply(again)).unwrap(), whole);
    }
    same(node.answers().await);
    node.restart();
    assert_eq!(node.follow().await, [0; 0]);
    same(node.answers().await);
    same_rolling(node.rolling().await);

    // Nothing that says what a task is about leaves the Hub.
    let file = std::fs::read_to_string(node.folder.path().join("facts")).unwrap();
    assert!(file.contains("rate_limited") && !file.contains("secret") && !file.contains("thread"));
}

/// Whatever statement changes what a report reads, the task gets the next revision with it, and the copy that follows is
/// the one that a node without any would get.
#[laravel::test(app = crate::tests::app)]
async fn every_change_of_a_fact_reaches_the_copy(_app: laravel::Application) {
    fixture::seed(3, 60).await;
    let db = laravel::db::default_connection().unwrap();
    let mut node = Node::new(fixture::now());
    node.follow().await;
    // One task with something of everything.
    for statement in [
        "INSERT INTO tasks (id, project_id, number, title, brief, status, started_at, created_at, updated_at)
         VALUES (900, 1, 900, 't', 'b', 'running', '2026-12-26T08:00:00Z', '2026-12-26T07:00:00Z', '2026-12-26T08:00:00Z')",
        "INSERT INTO tasks (id, project_id, parent_id, position, title, brief, status, created_at, updated_at)
         VALUES (901, 1, 900, 1, 't', 'b', 'running', '2026-12-26T07:00:00Z', '2026-12-26T08:00:00Z')",
    ] {
        run(statement).await;
    }
    node.follow().await;
    for statement in [
        "INSERT INTO task_publications (task_id, pull_request)
         VALUES (900, '{\"number\": 900, \"url\": \"https://github.com/acme/alpha/pull/900\"}')",
        "UPDATE task_publications SET published_at = '2026-12-26T08:30:00Z' WHERE task_id = 900",
        "UPDATE task_publications SET pr_ready_at = '2026-12-26T08:40:00Z' WHERE task_id = 900",
        "UPDATE task_publications SET pr_enqueued_at = '2026-12-26T08:50:00Z' WHERE task_id = 900",
        "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
         VALUES (900, 'c', 900, 'u', '2026-12-26T08:30:00Z')",
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (900, 900, 901, 'implementer', 's', 'p', 'sol', 'high', 'done', 't')",
        "UPDATE task_agents SET model = 'opus' WHERE id = 900",
        "INSERT INTO task_agent_conversations (id, agent_id, environment_id, conversation_id, provider, model)
         VALUES (900, 900, 'e', 'c', 'p', 'opus')",
        "UPDATE task_agent_conversations SET usage = (SELECT usage FROM task_agents
             WHERE json_extract(usage, '$.turnsWithoutUsage') = 0 AND json_extract(usage, '$.totals.turns') > 0 LIMIT 1)
         WHERE id = 900",
        "INSERT INTO task_handoffs (id, task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (900, 900, 901, 900, 'r', 'review', 'c', '{}', '2026-12-26T08:45:00Z')",
        "UPDATE task_handoffs SET receipt = '{\"verdict\": \"changes_requested\"}' WHERE id = 900",
        "INSERT INTO task_feedback_fixups (task_id, source) VALUES (900, 'ci:1')",
        "UPDATE task_feedback_fixups SET subtask_id = 901 WHERE task_id = 900",
        "INSERT INTO task_corrections (task_id, round, request_id, feedback, feedback_sha256, prior_candidate_commit,
             operation_id, created_at) VALUES (900, 1, 'r', 'f', 's', 'c', 'o', 't')",
        "INSERT INTO task_checks (id, task_id, work_id, handoff_id, kind, commit_sha, status, safe_summary, created_at)
         VALUES (900, 900, 901, 1, 'command', 'c', 'error', 's', 't')",
        "UPDATE task_checks SET status = 'passed' WHERE id = 900",
        "UPDATE tasks SET attention_reason = 'turn_failed', attention_since = '2026-12-26T09:00:00Z',
             updated_at = '2026-12-26T09:00:00Z' WHERE id = 900",
        "INSERT INTO task_turn_failures (id, task_id, agent_id, run_id, reason, outcome, failed_at)
         VALUES (900, 900, 900, 'run:900', 'rate_limited', 'observed', '2026-12-26T09:00:00Z')",
        "UPDATE task_turn_failures SET attention_event_id = (SELECT max(id) FROM task_attention_events WHERE task_id = 900)
         WHERE id = 900",
        "UPDATE task_turn_failures SET outcome = 'retried', recovered_at = '2026-12-26T09:10:00Z' WHERE id = 900",
        "UPDATE tasks SET attention_reason = NULL, updated_at = '2026-12-26T09:10:00Z' WHERE id = 900",
        "UPDATE task_attention_events SET cleared_at = NULL WHERE task_id = 900",
        "INSERT INTO task_pull_state (project_id, pull_request, failed_check, failed_at) VALUES (1, 900, 'test', '2026-01-01T00:00:00Z')",
        "UPDATE task_pull_state SET open = 0 WHERE pull_request = 900",
        "INSERT INTO pull_requests (project_id, repository_id, number, url, state, created_at)
         VALUES (1, 101, 900, 'https://github.com/acme/alpha/pull/900', 'open', '2026-12-01T00:00:00Z')",
        "UPDATE pr_sources SET repository = 'acme/renamed' WHERE project_id = 1",
        "UPDATE projects SET repository_identity = 'github.com/acme/renamed' WHERE id = 1",
        "UPDATE pull_requests SET state = 'closed' WHERE number = 900",
        "UPDATE tasks SET mode = 'interactive' WHERE id = 900",
        // Merged, then finished, deployed and rolled back, each later than the one before.
        "UPDATE tasks SET merged_at = '2026-12-26T10:00:00Z', ready_at = '2026-12-26T07:30:00Z' WHERE id = 900",
        "UPDATE tasks SET status = 'completed', ended_at = '2026-12-26T10:01:00Z' WHERE id = 900",
        "INSERT INTO task_interventions (id, task_id, kind, created_at) VALUES (900, 900, 'turn', 't')",
        "INSERT INTO task_main_repairs (id, project_id, base_branch, base_sha, check_name, task_id, created_at)
         VALUES (900, 1, 'main', 'b', 'c', 900, 't')",
        "UPDATE tasks SET deploy_outcome = 'verified', deployed_at = '2026-12-26T10:20:00Z' WHERE id = 900",
        "UPDATE tasks SET deploy_outcome = 'rolled_back', deployed_at = NULL WHERE id = 900",
        "UPDATE tasks SET deploy_outcome = 'untracked', external_commit = 0, external_touch = 0 WHERE id = 900",
        "INSERT INTO activities (command, method, http_status, target_type, target_id, created_at)
         VALUES ('task:wake', 'POST', 202, 'task', '900', '2026-12-26T09:00:00Z')",
        "DELETE FROM task_main_repairs WHERE id = 900",
        "UPDATE task_maintenance_rounds SET task_ids = json_insert(task_ids, '$[#]', 900) WHERE project_id = 1",
        "DELETE FROM task_maintenance_rounds WHERE project_id = 1",
        "DELETE FROM task_interventions WHERE id = 900",
        "DELETE FROM task_checks WHERE id = 900",
        "DELETE FROM task_handoffs WHERE id = 900",
        "DELETE FROM task_agent_conversations WHERE id = 900",
        "DELETE FROM task_agents WHERE id = 900",
        "DELETE FROM task_turn_failures WHERE id = 900",
        // A subtask is no row of its own.
        "UPDATE tasks SET number = NULL, position = 9, parent_id = 1 WHERE id = 900",
        "UPDATE tasks SET number = 900, position = NULL, parent_id = NULL WHERE id = 900",
        // The Project's other tasks go with it, and one that takes a free ID is another task.
        "DELETE FROM tasks WHERE id = 900",
        "INSERT INTO tasks (id, project_id, number, title, brief, status, ended_at, created_at, updated_at)
         VALUES (900, 2, 900, 't', 'b', 'failed', '2026-12-26T10:00:00Z', '2026-12-26T07:00:00Z', '2026-12-26T08:00:00Z')",
        "DELETE FROM projects WHERE id = 1",
    ] {
        let before = head(&db).await.unwrap();
        run(statement).await;
        let after = head(&db).await.unwrap();
        assert!(after.revision > before.revision, "no revision: {statement}");
        assert!(!node.follow().await.is_empty(), "{statement}");
        let anew = Node::new(node.now);
        anew.follow().await;
        for period in [Period::SixHours, Period::Month] {
            assert_eq!(node.report(None, period).await, anew.report(None, period).await, "{statement}");
        }
    }
    node.restart();
    assert_eq!(node.follow().await, [0; 0]);
    let report = node.report(None, Period::Month).await;
    assert!(
        report
            .projects
            .iter()
            .all(|project| project.project_id != 1)
    );

    // What no report reads, and a change that changes nothing, sends nothing.
    let before = head(&db).await.unwrap();
    for statement in [
        "UPDATE tasks SET title = 'another', brief = 'another'",
        "UPDATE tasks SET status = status, updated_at = updated_at",
        "UPDATE pull_requests SET additions = 9, state = state",
        "UPDATE task_agents SET state = 'idle'",
        "INSERT INTO activities (command, method, http_status, target_type, target_id, created_at)
         VALUES ('instance:wake', 'POST', 202, 'instance', '2', 't')",
    ] {
        run(statement).await;
        assert_eq!(head(&db).await.unwrap(), before, "{statement}");
    }
}

/// A restored database turns the revisions back and has another epoch. The copy of the time before is made anew, also when
/// the restored history has come further by now.
#[laravel::test(app = crate::tests::app)]
async fn a_restored_history_is_copied_anew(_app: laravel::Application) {
    fixture::seed(4, 40).await;
    let node = Node::new(fixture::now());
    node.follow().await;
    run("UPDATE counter_epoch SET epoch = '000000000000000000000000000000e2'").await;
    run("DELETE FROM tasks WHERE id > 30 AND parent_id IS NULL").await;
    assert_ne!(node.follow().await, [0; 0]);
    let anew = Node::new(node.now);
    anew.follow().await;
    assert_eq!(
        node.report(None, Period::Month).await,
        anew.report(None, Period::Month).await
    );
}

#[laravel::test(app = crate::tests::app)]
async fn first_pass_excludes_publications_before_revision_history_cutoff(
    _app: laravel::Application,
) {
    let db = laravel::db::default_connection().unwrap();

    db.query(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'Alpha', 'alpha', 'ALP', 'github_app', 'github.com/acme/alpha')",
    )
    .statement()
    .await
    .unwrap();

    let seed = async |task_id: i64, pr_number: i64, published_at: &str, revisions: usize| {
        let url = format!("https://github.com/acme/alpha/pull/{pr_number}");
        db.query(
            "INSERT INTO tasks (id, project_id, number, title, brief, status, merged_at, created_at, updated_at)
             VALUES (?1, 1, ?2, 't', 'b', 'completed', ?3, ?4, ?3)",
        )
        .bind(task_id)
        .bind(pr_number)
        .bind(own_hour(task_id))
        .bind(published_at)
        .statement()
        .await
        .unwrap();
        db.query(
            "INSERT INTO task_publications (task_id, pull_request, published_at)
             VALUES (?1, ?2, ?3)",
        )
        .bind(task_id)
        .bind(
            serde_json::json!({"number": pr_number, "url": url, "commit": "a".repeat(40)})
                .to_string(),
        )
        .bind(published_at)
        .statement()
        .await
        .unwrap();
        for rev in 0..revisions {
            let sha = format!("{rev:040x}");
            db.query(
                "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(task_id)
            .bind(sha)
            .bind(pr_number)
            .bind(&url)
            .bind(published_at)
            .statement()
            .await
            .unwrap();
        }
    };

    // Published before 2026-12-23T00:00:00Z with 1 backfilled revision: excluded from denominator.
    seed(1, 10, "2026-12-22T23:59:59Z", 1).await;
    // Published at/after 2026-12-23T00:00:00Z with 1 revision: counted as pass.
    seed(2, 11, "2026-12-23T00:00:00Z", 1).await;
    // Published after cutoff with 2 revisions: counted as fail.
    seed(3, 12, "2026-12-23T01:00:00Z", 2).await;

    let node = Node::new(at("2026-12-24T18:00:00Z"));
    node.follow().await;
    // Of the two that count, one passed.
    let report = node.report(Some(1), Period::Day).await;
    assert_eq!(
        (report.current.merged, report.current.pr_first_pass),
        (3, Some(0.5))
    );
    // The first is in no share, the second passed and the third did not.
    for (task, first_pass) in [(1, None), (2, Some(1.0)), (3, Some(0.0))] {
        let own = in_own_hour(&report, task);
        assert_eq!(
            (own.merged, own.pr_first_pass),
            (1, first_pass),
            "task {task}"
        );
    }
}

#[laravel::test(app = crate::tests::app)]
async fn checks_reruns_counts_only_executed_settlements(_app: laravel::Application) {
    let db = laravel::db::default_connection().unwrap();

    db.query(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'Alpha', 'alpha', 'ALP', 'github_app', 'github.com/acme/alpha')",
    )
    .statement()
    .await
    .unwrap();

    let seed_task = async |task_id: i64| {
        db.query(
            "INSERT INTO tasks (id, project_id, number, title, brief, status, merged_at, created_at, updated_at)
             VALUES (?1, 1, ?1, 't', 'b', 'completed', ?2, ?2, ?2)",
        )
        .bind(task_id)
        .bind(own_hour(task_id))
        .statement()
        .await
        .unwrap();
    };
    let seed_check = async |task_id: i64, op_id: &str, status: &str| {
        db.query(
            "INSERT INTO task_checks (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, safe_summary, created_at)
             VALUES (?1, ?1, 1, ?2, 'command', ?3, ?4, 's', ?5)",
        )
        .bind(task_id)
        .bind(op_id)
        .bind("a".repeat(40))
        .bind(status)
        .bind(own_hour(task_id))
        .statement()
        .await
        .unwrap();
    };

    // Task 1: error, refused, unverified settlements never executed; followed by 1 passed run -> 0 reruns.
    seed_task(1).await;
    seed_check(1, "op-1", "error").await;
    seed_check(1, "op-2", "refused").await;
    seed_check(1, "op-3", "unverified").await;
    seed_check(1, "op-4", "passed").await;

    // Task 2: error followed by failed then passed -> 2 executed runs -> 1 rerun.
    seed_task(2).await;
    seed_check(2, "op-5", "error").await;
    seed_check(2, "op-6", "failed").await;
    seed_check(2, "op-7", "passed").await;

    // Task 3: a failed run, then one without a Project check, which also executed -> 1 rerun.
    seed_task(3).await;
    seed_check(3, "op-8", "failed").await;
    seed_check(3, "op-9", "unconfigured").await;

    let node = Node::new(at("2026-12-24T18:00:00Z"));
    node.follow().await;
    let report = node.report(Some(1), Period::Day).await;
    assert_eq!(
        (report.current.merged, report.current.checks_reruns),
        (3, Some(2.0 / 3.0))
    );
    for (task, reruns) in [(1, 0.0), (2, 1.0), (3, 1.0)] {
        let own = in_own_hour(&report, task);
        assert_eq!(
            (own.merged, own.checks_reruns),
            (1, Some(reruns)),
            "task {task}"
        );
    }
}

#[laravel::test(app = crate::tests::app)]
async fn stuck_prs_counts_open_prs_older_than_two_hours(_app: laravel::Application) {
    let db = laravel::db::default_connection().unwrap();
    let now = at("2026-12-27T12:00:00Z");
    let ts = |time: DateTime<Utc>| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    db.query(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'Alpha', 'alpha', 'ALP', 'github_app', 'github.com/acme/alpha')",
    )
    .statement()
    .await
    .unwrap();
    db.query(
        "INSERT INTO pr_sources (project_id, repository_id, repository)
         VALUES (1, 100, 'acme/alpha')",
    )
    .statement()
    .await
    .unwrap();

    let seed = async |task_id: i64,
                      number: i64,
                      state: &str,
                      created: DateTime<Utc>,
                      merged: Option<DateTime<Utc>>| {
        let url = format!("https://github.com/acme/alpha/pull/{number}");
        let status = if merged.is_some() {
            "completed"
        } else {
            "waiting_for_review"
        };
        db.query(
            "INSERT INTO tasks (id, project_id, number, title, brief, status, merged_at, created_at, updated_at)
             VALUES (?1, 1, ?2, 't', 'b', ?3, ?4, ?5, ?5)",
        )
        .bind(task_id)
        .bind(number)
        .bind(status)
        .bind(merged.map(ts))
        .bind(ts(created))
        .statement()
        .await
        .unwrap();
        db.query(
            "INSERT INTO task_publications (task_id, pull_request, published_at)
             VALUES (?1, ?2, ?3)",
        )
        .bind(task_id)
        .bind(
            serde_json::json!({"number": number, "url": url, "commit": "a".repeat(40)}).to_string(),
        )
        .bind(ts(created))
        .statement()
        .await
        .unwrap();
        db.query(
            "INSERT INTO pull_requests (project_id, repository_id, number, url, state, created_at)
             VALUES (1, 100, ?1, ?2, ?3, ?4)",
        )
        .bind(number)
        .bind(url)
        .bind(state)
        .bind(ts(created))
        .statement()
        .await
        .unwrap();
    };

    // Open and older than 2h: counted.
    seed(
        1,
        10,
        "open",
        now - TimeDelta::hours(2) - TimeDelta::seconds(1),
        None,
    )
    .await;
    // Open and newer than 2h (and exactly 2h): ignored.
    seed(2, 11, "open", now - TimeDelta::minutes(30), None).await;
    seed(3, 12, "open", now - TimeDelta::hours(2), None).await;
    // Merged and older than 2h: ignored.
    seed(
        4,
        13,
        "merged",
        now - TimeDelta::hours(5),
        Some(now - TimeDelta::hours(1)),
    )
    .await;
    // Closed and older than 2h: ignored.
    seed(5, 14, "closed", now - TimeDelta::hours(5), None).await;

    // The open pull request of a task that failed long ago is as stuck as any.
    seed(6, 15, "open", now - TimeDelta::days(200), None).await;
    db.query("UPDATE tasks SET status = 'failed', ended_at = created_at WHERE id = 6")
        .statement()
        .await
        .unwrap();

    let node = Node::new(now);
    node.follow().await;
    for (project, stuck) in [(None, 2), (Some(1), 2), (Some(999), 0)] {
        let report = node.report(project, Period::OneHour).await;
        assert_eq!(report.current.stuck_prs, Some(stuck));
        assert_eq!(report.previous.stuck_prs, None);
        assert!(
            report
                .hourly
                .iter()
                .all(|hour| hour.summary.stuck_prs.is_none())
        );
    }
}

#[test]
fn a_conversation_reports_every_token_and_the_turns_that_miss_theirs() {
    let usage = |turns: u64, without: u64| {
        serde_json::json!({
            "threadId": "t",
            "totals": {
                "inputTokens": 1000, "cachedInputTokens": 600, "cacheCreationTokens": 100,
                "outputTokens": 200, "reasoningTokens": 50,
                "otherInputTokens": 30, "otherOutputTokens": 7, "turns": turns
            },
            "models": [],
            "turnsWithoutUsage": without,
            "costUsd": null,
            "costSource": "unreported"
        })
        .to_string()
    };
    let fact = |tokens, turns, missing| {
        Some(Usage {
            tokens,
            turns,
            missing,
        })
    };
    assert_eq!(reported(&usage(2, 0)), fact(1237, 2, 0));
    assert_eq!(reported(&usage(2, 1)), fact(1237, 2, 1));
    assert_eq!(reported(&usage(0, 0)), fact(0, 0, 0));
    assert_eq!(reported("{}"), None);
    // A live card shows what the finished turns reported, also while one is missing.
    let live = |text: String| insights::reported_tokens(&serde_json::from_str(&text).unwrap());
    assert_eq!(live(usage(2, 1)), Some(1237));
    assert_eq!(live(usage(0, 1)), None);
}

/// Writes `count` tasks from `first` on that merged and finished long ago, each with an agent, and answers their IDs.
async fn expired(first: i64, count: i64) -> std::ops::Range<i64> {
    let db = laravel::db::default_connection().unwrap();
    for statement in [
        "WITH RECURSIVE n (i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < ?1 + ?2)
         INSERT INTO tasks (id, project_id, number, title, brief, status, started_at, ended_at, merged_at, created_at,
                            updated_at)
         SELECT i, 1, i, 't', 'b', 'completed', '2026-03-01 08:00:00+00:00', '2026-03-01 10:00:00+00:00',
                '2026-03-01 09:00:00+00:00', '2026-03-01 07:00:00+00:00', '2026-03-01 10:00:00+00:00' FROM n",
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         SELECT id, id, 'implementer', 's', 'p', 'sol', 'high', 'done', 't' FROM tasks WHERE id >= ?1 AND id < ?1 + ?2",
    ] {
        db.query(statement).bind(first).bind(count).statement().await.unwrap();
    }
    first..first + count
}

/// A new copy costs what the report needs. It reads and sends nothing of the tasks that no window reaches, however many
/// there are, and it has the old ones that something recent happened to.
#[laravel::test(app = crate::tests::app)]
async fn a_new_copy_skips_the_expired_archive(_app: laravel::Application) {
    use std::sync::{Arc, Mutex};
    run(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'alpha', 'alpha', 'alpha', 'github_app', 'github.com/acme/alpha')",
    )
    .await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 101, 'acme/alpha')").await;
    let archive = expired(1_000, 450).await;
    // Old tasks, each kept by one recent thing, in between as many that nothing keeps.
    let kept = expired(2_000, 9).await;
    let more = expired(3_000, 450).await;
    for statement in [
        "UPDATE tasks SET status = 'running', ended_at = NULL, merged_at = NULL WHERE id = 2000",
        "UPDATE tasks SET merged_at = '2026-12-20 10:00:00+00:00' WHERE id = 2001",
        "UPDATE tasks SET ended_at = '2026-12-20T10:00:00Z' WHERE id = 2002",
        "UPDATE tasks SET started_at = '2026-12-20 10:00:00+00:00' WHERE id = 2003",
        "INSERT INTO task_attention_events (id, task_id, reason, flagged_at, cleared_at)
         VALUES (1, 2004, 'turn_failed', '2026-12-20 10:00:00+00:00', '2026-12-20 11:00:00+00:00')",
        "INSERT INTO task_turn_failures (task_id, agent_id, run_id, reason, outcome, failed_at)
         VALUES (2005, 1, 'run:1', 'rate_limited', 'retried', '2026-12-20 10:00:00+00:00')",
        "UPDATE tasks SET status = 'failed', merged_at = NULL WHERE id = 2006",
        "INSERT INTO task_publications (task_id, pull_request)
         VALUES (2006, '{\"number\": 6, \"url\": \"https://github.com/acme/alpha/pull/6\"}')",
        "INSERT INTO pull_requests (project_id, repository_id, number, url, state, created_at)
         VALUES (1, 101, 6, 'https://github.com/acme/alpha/pull/6', 'open', '2026-03-01 09:00:00+00:00')",
    ] {
        run(statement).await;
    }
    let reads = Arc::new(Mutex::new(Vec::<i64>::new()));
    let sink = Arc::clone(&reads);
    laravel::db::listen(move |query| {
        if query.sql.contains("'changes_requested'") {
            let ids: String =
                serde_json::from_str(query.bindings[0].value.as_ref().unwrap()).unwrap();
            let ids: Vec<i64> = serde_json::from_str(&ids).unwrap();
            sink.lock().unwrap().extend(ids);
        }
    });
    let node = Node::new(at("2026-12-26T10:42:05Z"));
    let sent = node.follow().await;
    assert_eq!(
        sent,
        [7],
        "one page, and nothing about the {} others",
        archive.count() + more.count()
    );
    let mut read = std::mem::take(&mut *reads.lock().unwrap());
    read.sort_unstable();
    assert_eq!(read, kept.take(7).collect::<Vec<_>>());
    let report = node.report(None, Period::Month).await;
    assert_eq!(
        (
            report.current.merged,
            report.current.stuck_prs,
            report.open.total
        ),
        (1, Some(1), 1)
    );
}

/// The seed leaves out what does not matter, and what changes meanwhile still arrives: on tasks the copy has, on ones it has
/// yet to get, and on ones that it was not to get.
#[laravel::test(app = crate::tests::app)]
async fn changes_during_a_seed_follow_it(_app: laravel::Application) {
    run(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'alpha', 'alpha', 'alpha', 'github_app', 'github.com/acme/alpha')",
    )
    .await;
    expired(1, 300).await;
    let open = expired(1_000, 250).await;
    expired(2_000, 300).await;
    run("UPDATE tasks SET status = 'running', ended_at = NULL, merged_at = NULL WHERE id BETWEEN 1000 AND 1249").await;
    let node = Node::new(at("2026-12-26T10:42:05Z"));
    let first = node.step().await;
    assert_eq!(first.tasks.len(), PAGE);
    for statement in [
        // The copy has the first and the third, and not yet the others.
        "DELETE FROM tasks WHERE id = 1000",
        "DELETE FROM tasks WHERE id = 1249",
        "UPDATE tasks SET merged_at = '2026-12-26 10:00:00+00:00' WHERE id IN (1001, 1248)",
        // Two of the archive: one matters now, and one is gone.
        "UPDATE tasks SET merged_at = '2026-12-26 10:00:00+00:00' WHERE id = 5",
        "DELETE FROM tasks WHERE id = 2005",
    ] {
        run(statement).await;
    }
    let sent = node.follow().await;
    // The rest of the seed without the two that changed, and then the changes. Nothing is said of the two that went before the
    // copy had them.
    assert_eq!(sent, [open.count() - PAGE - 2, 4]);
    let report = node.report(None, Period::Month).await;
    assert_eq!((report.current.merged, report.open.total), (3, 248));
    let anew = Node::new(node.now);
    anew.follow().await;
    assert_eq!(report, anew.report(None, Period::Month).await);
    let whole = node.cursor();
    assert_eq!(node.store.sync(FactsCall::Apply(first)).unwrap(), whole);
}

/// Collects the tasks whose facts are read from here on.
fn fact_reads() -> impl Fn() -> BTreeSet<i64> {
    let reads = std::sync::Arc::new(std::sync::Mutex::new(BTreeSet::new()));
    let sink = std::sync::Arc::clone(&reads);
    laravel::db::listen(move |query| {
        if query.sql.contains("'changes_requested'") {
            let ids = query.bindings[0].value.as_ref().unwrap();
            let ids: String = serde_json::from_str(ids).unwrap();
            let ids: Vec<i64> = serde_json::from_str(&ids).unwrap();
            sink.lock().unwrap().extend(ids);
        }
    });
    move || std::mem::take(&mut *reads.lock().unwrap())
}

/// The archive costs a copy nothing when it changes either: in the middle of the seed, and once the copy is complete. Nothing
/// of it is read or sent. What the copy does have still goes when it is deleted or matters no more.
#[laravel::test(app = crate::tests::app)]
async fn a_changing_archive_costs_a_copy_nothing(_app: laravel::Application) {
    run(
        "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
         VALUES (1, 'alpha', 'alpha', 'alpha', 'github_app', 'github.com/acme/alpha')",
    )
    .await;
    run("INSERT INTO pr_sources (project_id, repository_id, repository) VALUES (1, 101, 'acme/alpha')").await;
    let open = expired(10_000, 250).await;
    run("UPDATE tasks SET status = 'running', ended_at = NULL, merged_at = NULL WHERE id >= 10000")
        .await;
    // Closed long ago and published, and old plans that nobody started.
    expired(1, 450).await;
    run("INSERT INTO task_publications (task_id, pull_request)
         SELECT id, json_object('number', id, 'url', 'https://github.com/acme/alpha/pull/' || id) FROM tasks WHERE id <= 450").await;
    expired(1_000, 50).await;
    run("UPDATE tasks SET status = 'backlog', started_at = NULL, ended_at = NULL, merged_at = NULL WHERE id BETWEEN 1000 AND 1049").await;
    let read = fact_reads();
    let node = Node::new(at("2026-12-26T10:42:05Z"));
    let mut had = BTreeSet::new();
    // Each round changes all of the archive, in every way that it can change.
    for round in 0..2 {
        if round == 0 {
            assert_eq!(node.step().await.tasks.len(), PAGE);
        }
        for statement in [
            "UPDATE pr_sources SET repository = repository || '-renamed'",
            "UPDATE projects SET repository_identity = repository_identity || '-renamed'",
            "UPDATE tasks SET updated_at = updated_at || ' ' WHERE id < 10000",
            "INSERT INTO activities (command, method, http_status, target_type, target_id, created_at)
             SELECT 'task:archive', 'POST', 202, 'task', id, '2026-12-26 10:00:00+00:00' FROM tasks WHERE id <= 450",
            "DELETE FROM tasks WHERE id IN (SELECT min(id) FROM tasks UNION SELECT 1000 + (SELECT count(*) % 2 FROM tasks))",
        ] {
            run(statement).await;
        }
        node.follow().await;
        assert_eq!(
            read(),
            if round == 0 {
                open.clone().collect()
            } else {
                BTreeSet::new()
            },
            "round {round}"
        );
        for change in node
            .pages
            .lock()
            .unwrap()
            .drain(..)
            .flat_map(|page| page.tasks)
        {
            assert!(
                open.contains(&change.task) && change.facts.is_some(),
                "round {round}: {change:?}"
            );
            had.insert(change.task);
        }
    }
    assert_eq!(had, open.clone().collect());

    // One that the copy has is deleted, one turns out to have ended long ago, and one of the archive counts again.
    for statement in [
        "DELETE FROM tasks WHERE id = 10000",
        "UPDATE tasks SET status = 'completed', ended_at = '2026-03-01 10:00:00+00:00' WHERE id = 10001",
        "UPDATE tasks SET merged_at = '2026-12-26 10:00:00+00:00' WHERE id = 100",
    ] {
        run(statement).await;
    }
    node.follow().await;
    assert_eq!(read(), [100].into());
    let sent: Vec<_> = node
        .pages
        .lock()
        .unwrap()
        .drain(..)
        .flat_map(|page| page.tasks)
        .collect();
    let sent: Vec<_> = sent
        .iter()
        .map(|change| (change.task, change.facts.is_some()))
        .collect();
    assert_eq!(sent, [(10_000, false), (10_001, false), (100, true)]);
    let anew = Node::new(node.now);
    anew.follow().await;
    assert_eq!(
        node.report(None, Period::Month).await,
        anew.report(None, Period::Month).await
    );
}

/// The seed looks for the tasks that can matter through indexes, and a change asks the same of its one task. Neither misses a
/// task that a report counts, and both agree.
#[laravel::test(app = crate::tests::app)]
async fn the_seed_and_the_changes_choose_the_same_tasks(_app: laravel::Application) {
    fixture::seed(7, 220).await;
    // Older than any window, and by nothing but its red check or its open pull request still there.
    expired(5_000, 40).await;
    for statement in [
        "UPDATE tasks SET status = 'backlog', started_at = NULL, ended_at = NULL, merged_at = NULL WHERE id IN (5000, 5001)",
        "UPDATE tasks SET status = 'failed', merged_at = NULL WHERE id = 5002",
        "INSERT INTO task_publications (task_id, pull_request)
         SELECT id, json_object('number', id, 'url', 'https://github.com/acme/alpha/pull/' || id) FROM tasks WHERE id IN (5000, 5002)",
        "INSERT INTO task_pull_state (project_id, pull_request, failed_at) VALUES (1, 5000, '2026-03-01 10:00:00+00:00')",
        "INSERT INTO pull_requests (project_id, repository_id, number, url, state, created_at)
         VALUES (1, 101, 5002, 'https://github.com/acme/alpha/pull/5002', 'open', '2026-03-01 10:00:00+00:00')",
    ] {
        run(statement).await;
    }
    let db = laravel::db::default_connection().unwrap();
    let head = head(&db).await.unwrap();
    let since = horizon(fixture::now());
    let chosen = async |select: &'static str| -> BTreeSet<i64> {
        let rows = db
            .query(select)
            .bind(0)
            .bind(i64::try_from(head.revision).unwrap())
            .bind(since.format("%Y-%m-%d").to_string())
            .bind(10_000)
            .select()
            .await
            .unwrap();
        rows.iter().map(|row| row.try_get(0).unwrap()).collect()
    };
    let seed = chosen(SEED).await;
    assert_eq!(seed, chosen(CHANGED).await);
    let ids = db
        .query("SELECT id FROM tasks WHERE parent_id IS NULL")
        .select()
        .await
        .unwrap();
    let ids: Vec<i64> = ids.iter().map(|row| row.try_get(0).unwrap()).collect();
    let matter: BTreeSet<i64> = facts(&db, &ids)
        .await
        .unwrap()
        .into_values()
        .filter(|facts| facts.matter(since))
        .map(|facts| facts.id)
        .collect();
    assert!(matter.is_subset(&seed), "{:?}", matter.difference(&seed));
    assert!(matter.contains(&5000) && matter.contains(&5002));
    // Beyond those are only the ones of the first day, as the date alone decides there.
    assert!(
        seed.len() - matter.len() <= 2,
        "{:?}",
        seed.difference(&matter)
    );
    assert!(ids.len() - seed.len() > 35);
}
