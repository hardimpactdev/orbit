use laravel::db::Transaction;

/// The revisions of the task facts, which the node that runs Metrics copies for the Tasks report (`crate::maintenance::facts`).
///
/// `task_fact_revisions` holds one row for each top-level task: the revision of its latest change, which no other task has.
/// Every change of what the report reads gives its task the next one, whichever statement makes it, in the same transaction.
/// So the rows after a revision are the tasks that changed since, also when Tasks or Metrics was off then. The row of a
/// deleted task stays and tells that it is gone. A task of today starts with a revision in the order of its ID. `sent` is
/// whether the facts of the task were ever sent to a node, so that nothing is said about one that no copy can have.
///
/// `task_maintenance_round_tasks` has the tasks of each dependency round (`task_maintenance_rounds.task_ids`), so that a task
/// finds its rounds by index. Triggers keep it. The other indexes are for finding the tasks that a new copy needs, by their
/// state and the times that matter, without a look at the rest of the history.
///
/// The triggers name every table and column the facts are read from. A migration that rebuilds one of those tables drops its
/// triggers and has to make them again ([`triggers`], [`ROUNDS`]).
///
/// Additive only: a Hub rolled back to the previous release goes on counting revisions and reads none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_fact_revisions (
            task_id INTEGER PRIMARY KEY,
            revision INTEGER NOT NULL UNIQUE,
            sent INTEGER NOT NULL DEFAULT 0 CHECK (sent IN (0, 1))
        )",
        "INSERT INTO task_fact_revisions (task_id, revision)
         SELECT id, row_number() OVER (ORDER BY id) FROM tasks WHERE parent_id IS NULL",
        "CREATE INDEX task_publications_number ON task_publications (json_extract(pull_request, '$.number'))",
        "CREATE INDEX tasks_group_started ON tasks (started_at) WHERE parent_id IS NULL",
        "CREATE INDEX tasks_group_ended ON tasks (ended_at) WHERE parent_id IS NULL",
        "CREATE INDEX tasks_group_merged ON tasks (merged_at) WHERE parent_id IS NULL",
        "CREATE INDEX task_main_repairs_task ON task_main_repairs (task_id)",
        "CREATE INDEX task_pull_state_red ON task_pull_state (project_id, pull_request)
         WHERE open = 1 AND failed_at IS NOT NULL",
    ]
    .into_iter()
    .chain(ROUNDS)
    {
        tx.query(statement).statement().await?;
    }
    for trigger in triggers() {
        tx.query(laravel::db::AssertSqlSafe(trigger))
            .statement()
            .await?;
    }
    Ok(())
}

/// The table of the tasks in dependency rounds, with those of today, and what keeps it. Only integers in the list are tasks.
const ROUNDS: [&str; 5] = [
    "CREATE TABLE task_maintenance_round_tasks (
        task_id INTEGER NOT NULL,
        project_id INTEGER NOT NULL,
        week TEXT NOT NULL,
        PRIMARY KEY (task_id, project_id, week)
    ) WITHOUT ROWID",
    "INSERT INTO task_maintenance_round_tasks (task_id, project_id, week)
     SELECT DISTINCT j.value, r.project_id, r.week FROM task_maintenance_rounds r, json_each(r.task_ids) j
     WHERE j.type = 'integer'",
    "CREATE TRIGGER task_maintenance_round_tasks_inserted AFTER INSERT ON task_maintenance_rounds
     BEGIN
         INSERT INTO task_maintenance_round_tasks (task_id, project_id, week)
         SELECT DISTINCT j.value, NEW.project_id, NEW.week FROM json_each(NEW.task_ids) j WHERE j.type = 'integer';
     END",
    "CREATE TRIGGER task_maintenance_round_tasks_updated AFTER UPDATE OF project_id, week, task_ids
     ON task_maintenance_rounds
     BEGIN
         DELETE FROM task_maintenance_round_tasks
         WHERE task_id IN (SELECT j.value FROM json_each(OLD.task_ids) j WHERE j.type = 'integer')
           AND project_id = OLD.project_id AND week = OLD.week;
         INSERT INTO task_maintenance_round_tasks (task_id, project_id, week)
         SELECT DISTINCT j.value, NEW.project_id, NEW.week FROM json_each(NEW.task_ids) j WHERE j.type = 'integer';
     END",
    "CREATE TRIGGER task_maintenance_round_tasks_deleted AFTER DELETE ON task_maintenance_rounds
     BEGIN
         DELETE FROM task_maintenance_round_tasks
         WHERE task_id IN (SELECT j.value FROM json_each(OLD.task_ids) j WHERE j.type = 'integer')
           AND project_id = OLD.project_id AND week = OLD.week;
     END",
];

/// A table the facts are read from: its name, the columns they are made of, and the query for the tasks (`task_id`) whose
/// facts a `{row}` of it is in.
type Watched = (&'static str, &'static str, &'static str);

/// The row names its task. What changes for a whole Project names only the tasks whose facts it can change: those with an open
/// pull request. (A `+` before a number leaves it without an affinity, as the index on the publications needs it.)
const OWN: &str = "SELECT {row}.task_id AS task_id";

const WATCHED: [Watched; 19] = [
    (
        "tasks",
        "parent_id, project_id, status, mode, created_at, updated_at, ready_at, started_at, ended_at, merged_at, deployed_at, \
         deploy_outcome, todo_since, blocked_wait_ms, blocked_wait_at, attention_reason, admission_refusal, \
         track_touchless, external_commit, external_touch",
        "SELECT {row}.id AS task_id WHERE {row}.parent_id IS NULL",
    ),
    (
        "task_publications",
        "task_id, pull_request, published_at, pr_ready_at, pr_enqueued_at",
        OWN,
    ),
    ("task_published_revisions", "task_id", OWN),
    (
        "task_handoffs",
        "task_id, work_id, kind, receipt, created_at",
        OWN,
    ),
    ("task_feedback_fixups", "task_id, source, subtask_id", OWN),
    ("task_corrections", "task_id", OWN),
    ("task_checks", "task_id, status", OWN),
    ("task_agents", "task_id, scope_id, role, model, usage", OWN),
    (
        "task_agent_conversations",
        "agent_id, usage",
        "SELECT g.task_id FROM task_agents g WHERE g.id = {row}.agent_id",
    ),
    (
        "task_attention_events",
        "task_id, reason, flagged_at, cleared_at",
        OWN,
    ),
    (
        "task_turn_failures",
        "task_id, run_id, reason, error_class, error_code, retries, outcome, failed_at, recovered_at, \
         attention_event_id",
        OWN,
    ),
    ("task_interventions", "task_id, kind", OWN),
    ("task_main_repairs", "project_id, task_id", OWN),
    (
        "task_maintenance_rounds",
        "project_id, task_ids",
        "SELECT j.value AS task_id FROM json_each({row}.task_ids) j WHERE j.type = 'integer'",
    ),
    (
        "activities",
        "command, method, http_status, target_type, target_id, created_at",
        "SELECT t.id AS task_id FROM tasks t WHERE {row}.target_type = 'task'
             AND t.id = CAST({row}.target_id AS INTEGER) AND t.parent_id IS NULL",
    ),
    (
        "task_pull_state",
        "project_id, pull_request, failed_check, failed_at, open",
        "SELECT p.task_id FROM task_publications p JOIN tasks t ON t.id = p.task_id
         WHERE json_extract(p.pull_request, '$.number') = +{row}.pull_request AND t.project_id = {row}.project_id",
    ),
    (
        "pull_requests",
        "project_id, repository_id, number, url, state, created_at",
        "SELECT p.task_id FROM task_publications p JOIN tasks t ON t.id = p.task_id
         WHERE json_extract(p.pull_request, '$.number') = +{row}.number AND t.project_id = {row}.project_id",
    ),
    (
        "pr_sources",
        "project_id, repository_id, repository",
        "SELECT p.task_id FROM pull_requests q
         JOIN task_publications p ON json_extract(p.pull_request, '$.number') = +q.number
         JOIN tasks t ON t.id = p.task_id AND t.project_id = q.project_id
         WHERE q.project_id = {row}.project_id AND q.state = 'open'",
    ),
    (
        "projects",
        "repository_identity",
        "SELECT p.task_id FROM pull_requests q
         JOIN task_publications p ON json_extract(p.pull_request, '$.number') = +q.number
         JOIN tasks t ON t.id = p.task_id AND t.project_id = q.project_id
         WHERE q.project_id = {row}.id AND q.state = 'open'",
    ),
];

/// The statements that make every trigger.
fn triggers() -> impl Iterator<Item = String> {
    WATCHED.into_iter().flat_map(|(table, columns, tasks)| {
        let of = |row: &str| tasks.replace("{row}", row);
        let all = |row: &str| {
            let columns = columns.split(", ").map(|column| format!("{row}.{column}"));
            columns.collect::<Vec<_>>().join(", ")
        };
        let trigger = |name: &str, on: &str, tasks: &str| {
            format!(
                "CREATE TRIGGER task_facts_{table}_{name} AFTER {on}
                 BEGIN
                     INSERT INTO task_fact_revisions (task_id, revision)
                     SELECT task_id, (SELECT coalesce(max(revision), 0) FROM task_fact_revisions) + row_number() OVER ()
                     FROM ({tasks}) WHERE task_id IS NOT NULL
                     ON CONFLICT (task_id) DO UPDATE SET revision = excluded.revision;
                 END"
            )
        };
        let (old, new) = (of("OLD"), of("NEW"));
        [
            trigger("inserted", &format!("INSERT ON {table}"), &new),
            trigger(
                "updated",
                &format!(
                    "UPDATE OF {columns} ON {table} WHEN ({}) IS NOT ({})",
                    all("OLD"),
                    all("NEW")
                ),
                // A row can move from one task to another.
                &format!("{old} UNION {new}"),
            ),
            trigger("deleted", &format!("DELETE ON {table}"), &old),
        ]
    })
}
