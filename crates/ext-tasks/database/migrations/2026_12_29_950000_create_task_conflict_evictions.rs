use laravel::db::Transaction;

/// What bounds the recovery of Orbit's own pull requests from a merge conflict eviction (`pulls/eviction.rs`). None of it
/// is touched when a dequeue's record in `task_pull_state` is cleared; only the pull request's merge deletes it.
///
/// - `task_queue_memberships`: the head Orbit last asked GitHub to queue (`confirmed` 0) or knows was queued (`confirmed`
///   1), and the newest queue event GitHub showed before that. A later removal ended this membership.
/// - `task_queue_dequeues`: GitHub's last `dequeued` delivery that named each head, with its reason if it gave one.
/// - `task_conflict_evictions`: each head GitHub took out of its merge queue for a merge conflict.
/// - `task_conflict_reentries`: each evicted head and tip of `main` whose one further queue request was made, or that an
///   entry after a removal nobody could place may have been. A row is written before GitHub is asked, so no restart or
///   concurrent pass asks twice.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_queue_memberships (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            seen_event TEXT,
            confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
            recorded_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request)
        )",
        "CREATE TABLE task_queue_dequeues (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            reason TEXT,
            recorded_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, head_sha)
        )",
        "CREATE TABLE task_conflict_evictions (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            recorded_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, head_sha)
        )",
        "CREATE TABLE task_conflict_reentries (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            base_sha TEXT NOT NULL,
            spent_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, head_sha, base_sha)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
