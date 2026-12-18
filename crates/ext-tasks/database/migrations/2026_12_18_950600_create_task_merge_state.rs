use laravel::db::Transaction;

/// What Tasks remembers about task and Project pull requests between reads, taken over from the Factory.
///
/// - `task_pull_state`: per pull request, keyed by its head: the first red check on a head, which vetoes queue admission
///   until a new commit is pushed even when a rerun turns it green, and GitHub's last dequeue of the head, which holds a
///   manual dequeue until a new commit is pushed.
/// - `task_main_repairs`: the shared repair task for one check that is red on a Project's base branch. While it is
///   active, a task pull request whose every red check is also red on that branch waits for it instead of spending its
///   own red CI rounds.
///
/// Each table copies the rows of the Factory table it replaces when that table exists (`factory_pull_state`,
/// `factory_main_repairs`), so no veto or repair the Factory recorded before the switchover is lost. The Factory tables
/// stay as they are. Every statement can run again without changing what it did the first time.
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
            finished_at TEXT
        )",
        "CREATE UNIQUE INDEX IF NOT EXISTS task_main_repairs_active
         ON task_main_repairs (project_id, base_branch, check_name) WHERE finished_at IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    if exists(tx, "factory_pull_state").await? {
        tx.query(
            "INSERT OR IGNORE INTO task_pull_state
                (project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id, failed_at,
                 dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at)
             SELECT project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id, failed_at,
                 dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at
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
                (id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at)
             SELECT id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at
             FROM factory_main_repairs ORDER BY id",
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
