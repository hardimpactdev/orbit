use laravel::db::Transaction;

/// What Tasks remembers about task and Project pull requests between reads, taken over from the Factory.
///
/// - `task_pull_state`: per pull request, keyed by its head: the first red check on a head, which vetoes queue admission
///   until a new commit is pushed even when a rerun turns it green, and GitHub's last dequeue of the head, which holds a
///   manual dequeue until a new commit is pushed.
/// - `task_main_repairs`: the shared repair task for one check that is red on a Project's base branch. While it is
///   active, a task pull request whose every red check is also red on that branch waits for it instead of spending its
///   own red CI rounds. `resolved_base_sha` is the base commit where a finished repair's check was first seen green
///   again; until then, repairs of the check count toward the cap on repair tasks opened in a row.
/// - `task_first_ci`: the first conclusive CI result on a task's pull request, `passed` once every check on its head
///   settled green or `failed` at its first red check. Only the first is kept.
///
/// `task_pull_state.open` is whether the pull request was open when it was last read. A pull request closed unmerged
/// keeps its recorded red check, which vetoes it again if it reopens on the same head, but is no open work.
///
/// Each table copies the rows of the Factory table it replaces when that table exists (`factory_pull_state`,
/// `factory_main_repairs`, `factory_first_ci`), so no veto, repair or first CI result the Factory recorded before the
/// switchover is lost. The migration is named after the Factory migrations that shape those tables, so they have their
/// final columns when it copies them. The Factory tables stay as they are. Every statement can run again without
/// changing what it did the first time.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE IF NOT EXISTS task_pull_state (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            failed_sha TEXT,
            failed_check TEXT,
            failed_check_id INTEGER,
            failed_run_id INTEGER,
            failed_at TEXT,
            dequeued_sha TEXT,
            dequeued_reason TEXT,
            dequeued_group_sha TEXT,
            dequeued_at TEXT,
            open INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (project_id, pull_request)
        )",
        "CREATE TABLE IF NOT EXISTS task_main_repairs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            base_branch TEXT NOT NULL,
            base_sha TEXT NOT NULL,
            check_name TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            finished_at TEXT,
            resolved_base_sha TEXT
        )",
        "CREATE UNIQUE INDEX IF NOT EXISTS task_main_repairs_active
         ON task_main_repairs (project_id, base_branch, check_name) WHERE finished_at IS NULL",
        "CREATE TABLE IF NOT EXISTS task_first_ci (
            task_id INTEGER PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN ('passed', 'failed')),
            first_check TEXT,
            recorded_at TEXT NOT NULL
        )",
        "CREATE INDEX IF NOT EXISTS task_first_ci_project ON task_first_ci (project_id, recorded_at)",
    ] {
        tx.query(statement).statement().await?;
    }
    if exists(tx, "factory_pull_state").await? {
        tx.query(
            "INSERT OR IGNORE INTO task_pull_state
                (project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id, failed_at,
                 dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at, open)
             SELECT project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id, failed_at,
                 dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at, open
             FROM factory_pull_state",
        )
        .statement()
        .await?;
    }
    if exists(tx, "factory_main_repairs").await? {
        // The Factory's IDs are kept, so a copy that runs again skips every row it already copied. An active repair of a
        // check that already has one is skipped by the unique index.
        tx.query(
            "INSERT OR IGNORE INTO task_main_repairs
                (id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at,
                 resolved_base_sha)
             SELECT id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at,
                 resolved_base_sha
             FROM factory_main_repairs ORDER BY id",
        )
        .statement()
        .await?;
    }
    if exists(tx, "factory_first_ci").await? {
        tx.query(
            "INSERT OR IGNORE INTO task_first_ci
                (task_id, project_id, pull_request, head_sha, outcome, first_check, recorded_at)
             SELECT task_id, project_id, pull_request, head_sha, outcome, first_check, recorded_at
             FROM factory_first_ci",
        )
        .statement()
        .await?;
    }
    Ok(())
}

async fn exists(tx: &mut Transaction<'_>, table: &str) -> laravel::Result<bool> {
    let found: Option<i64> = tx
        .query("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .bind(table)
        .scalar()
        .await?;
    Ok(found.unwrap_or(0) > 0)
}
