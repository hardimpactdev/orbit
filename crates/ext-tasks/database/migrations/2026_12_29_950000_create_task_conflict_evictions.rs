use laravel::db::Transaction;

/// What bounds the recovery of Orbit's own pull requests from a merge conflict eviction (`pulls/eviction.rs`). None of it
/// is touched when a dequeue's record in `task_pull_state` is cleared; only the pull request's merge deletes it.
///
/// - `task_queue_memberships`: the head Orbit last asked GitHub to queue (`confirmed` 0) or knows was queued (`confirmed`
///   1), and the newest queue event GitHub showed before that. A later removal ended this membership.
/// - `task_queue_dequeues`: GitHub's last `dequeued` delivery that named each head, with its reason if it gave one. `placed`
///   says whether its removal was found among GitHub's queue events.
/// - `task_queue_removals`: each removal GitHub showed, with the head it took out once known (`head_sha`), the head that was
///   live when Orbit first saw it, and whether a delivery told of it.
/// - `task_queue_groups`: each synthetic commit of a merge group GitHub destroyed with the pull request in it. A removal that
///   names one names no head.
/// - `task_conflict_evictions`: each head GitHub took out of its merge queue for a merge conflict.
/// - `task_conflict_reentries`: each evicted head and tip of `main` whose one further queue request was made. A row is
///   written before GitHub is asked, so no restart or concurrent pass asks twice.
///
/// The deliveries `task_pull_state` holds for Orbit's own pull requests are taken over, also those without a reason or with
/// `UNKNOWN_REMOVAL_REASON`: their heads left the queue and nothing else says so. A destroyed group's record and a refused
/// merge or queue request are no such delivery. The group's own commit is taken over as one.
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
            placed INTEGER NOT NULL DEFAULT 0 CHECK (placed IN (0, 1)),
            recorded_at TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, head_sha)
        )",
        "CREATE TABLE task_queue_removals (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            event_id TEXT NOT NULL,
            head_sha TEXT,
            first_head_sha TEXT NOT NULL,
            delivered INTEGER NOT NULL CHECK (delivered IN (0, 1)),
            PRIMARY KEY (project_id, pull_request, event_id)
        )",
        "CREATE TABLE task_queue_groups (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            group_sha TEXT NOT NULL,
            PRIMARY KEY (project_id, pull_request, group_sha)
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
        "INSERT INTO task_queue_dequeues (project_id, pull_request, head_sha, reason, recorded_at)
         SELECT s.project_id, s.pull_request, s.dequeued_sha, s.dequeued_reason, COALESCE(s.dequeued_at, '')
         FROM task_pull_state s JOIN projects p ON p.id = s.project_id
         WHERE lower(p.repository_identity) = 'github.com/hardimpactdev/orbit' AND s.dequeued_sha IS NOT NULL
           AND CASE WHEN s.dequeued_reason IS NULL THEN s.dequeued_group_sha IS NULL
                ELSE s.dequeued_reason NOT IN
                    ('dequeued', 'invalidated', 'DIRECT_MERGE_REFUSED', 'ENQUEUE_REFUSED') END",
        "INSERT INTO task_queue_groups (project_id, pull_request, group_sha)
         SELECT s.project_id, s.pull_request, s.dequeued_group_sha
         FROM task_pull_state s JOIN projects p ON p.id = s.project_id
         WHERE lower(p.repository_identity) = 'github.com/hardimpactdev/orbit' AND s.dequeued_group_sha IS NOT NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
