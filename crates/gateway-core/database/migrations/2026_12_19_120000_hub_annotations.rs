use laravel::db::Transaction;

/// Canonical Hub annotations (`db::annotations`): one row per accepted capture, numbered per destination Project.
///
/// A row keeps five things apart: the capture source (`capture_environment_id`, `capture_id`, `surface`,
/// `capture_fingerprint`, `created_by`), never changed after intake; the current owner (`owner_environment_id`,
/// `owner_thread_id`), the only thread that sees the row; the display binding (`task_id`, `attempt_id`); the
/// destination (`project_id`, `instance_id`); and the temporary claimant (`claimant_thread_id`).
///
/// `task_id` and `attempt_id` are plain integers with no SQL foreign key: the Tasks extension owns `tasks` and
/// `task_agent_conversations`, which are absent when Tasks is disabled. The store asks the Tasks host whether a
/// binding still exists and treats a missing row as no binding.
///
/// `annotation_project_sequences` hands out each Project's numbers in the intake transaction and never gives one back.
/// `annotation_tombstones` keeps a removed capture's identity so a retry cannot bring it back. `annotation_requests`
/// holds each caller's request keys; a key names the capture it created, never a stored response, so a replay reads the
/// row as it is now and through the caller's own visibility.
///
/// Additive only: a Hub rolled back to the previous release leaves the tables unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE annotations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER REFERENCES instances (id) ON DELETE SET NULL,
            number INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('todo', 'in_progress', 'done')),
            comment TEXT NOT NULL,
            payload TEXT NOT NULL,
            summary TEXT,
            question INTEGER NOT NULL DEFAULT 0,
            surface TEXT NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            capture_fingerprint TEXT NOT NULL,
            created_by TEXT NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            task_id INTEGER,
            attempt_id INTEGER,
            claimant_thread_id TEXT,
            claimed_at TEXT,
            completed_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE (project_id, number),
            UNIQUE (capture_environment_id, capture_id),
            CHECK ((status = 'in_progress') = (claimant_thread_id IS NOT NULL))
        )",
        "CREATE INDEX annotations_owner ON annotations (owner_environment_id, owner_thread_id, project_id, number)",
        "CREATE INDEX annotations_claimant ON annotations (claimant_thread_id) WHERE claimant_thread_id IS NOT NULL",
        "CREATE INDEX annotations_task ON annotations (task_id, attempt_id) WHERE task_id IS NOT NULL",
        "CREATE INDEX annotations_attempt ON annotations (attempt_id) WHERE attempt_id IS NOT NULL",
        "CREATE INDEX annotations_instance ON annotations (instance_id) WHERE instance_id IS NOT NULL",
        "CREATE TABLE annotation_project_sequences (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            last_number INTEGER NOT NULL
        )",
        "CREATE TABLE annotation_tombstones (
            annotation_id INTEGER PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            number INTEGER NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            capture_fingerprint TEXT NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            removed_at TEXT NOT NULL,
            UNIQUE (project_id, number),
            UNIQUE (capture_environment_id, capture_id)
        )",
        "CREATE TABLE annotation_requests (
            caller TEXT NOT NULL,
            key TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (caller, key)
        )",
        "CREATE INDEX annotation_requests_capture ON annotation_requests (capture_environment_id, capture_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
