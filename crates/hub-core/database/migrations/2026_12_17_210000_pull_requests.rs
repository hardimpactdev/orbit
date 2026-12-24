use laravel::db::Transaction;

/// Durable Hub projection for GitHub pull requests (`pull_request.observe`): one source health
/// record per tracked Orbit Project and one projected PR row per `(project_id, repository_id, number)`.
///
/// Additive only: no existing table changes, so a Hub rolled back to the previous release leaves
/// these tables unused. Rows hold only normalized allowlisted facts — never tokens or raw webhook bodies.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE pr_sources (
            project_id INTEGER PRIMARY KEY
                REFERENCES projects (id) ON DELETE CASCADE,
            installation_id INTEGER NOT NULL,
            repository_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('current', 'unknown', 'rate_limited')),
            retry_after TEXT,
            last_reconciled_at TEXT,
            degraded_reason TEXT,
            updated_at TEXT NOT NULL
        )",
        "CREATE INDEX pr_sources_repository_id ON pr_sources (repository_id)",
        "CREATE INDEX pr_sources_installation_id ON pr_sources (installation_id)",
        "CREATE TABLE pull_requests (
            project_id INTEGER NOT NULL
                REFERENCES pr_sources (project_id) ON DELETE CASCADE,
            repository_id INTEGER NOT NULL,
            number INTEGER NOT NULL CHECK (number >= 1),
            node_id TEXT,
            repository TEXT NOT NULL,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('open', 'closed', 'merged')),
            is_draft INTEGER NOT NULL DEFAULT 0,
            head_branch TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            base_branch TEXT NOT NULL,
            author_json TEXT,
            labels_json TEXT NOT NULL DEFAULT '[]',
            requested_reviewers_json TEXT NOT NULL DEFAULT '[]',
            requested_teams_json TEXT NOT NULL DEFAULT '[]',
            review_decision TEXT,
            checks_state TEXT,
            mergeability TEXT,
            additions INTEGER NOT NULL DEFAULT 0,
            deletions INTEGER NOT NULL DEFAULT 0,
            changed_files INTEGER NOT NULL DEFAULT 0,
            comment_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            merged_at TEXT,
            closed_at TEXT,
            synced_at TEXT NOT NULL,
            row_hash TEXT NOT NULL,
            PRIMARY KEY (project_id, repository_id, number)
        )",
        "CREATE INDEX pull_requests_state_order
         ON pull_requests (state, updated_at DESC, repository_id ASC, number DESC)",
        "CREATE INDEX pull_requests_all_order
         ON pull_requests (updated_at DESC, repository_id ASC, number DESC)",
        "CREATE INDEX pull_requests_head_sha
         ON pull_requests (repository_id, head_sha)",
        "CREATE INDEX pull_requests_repo_number
         ON pull_requests (repository COLLATE NOCASE, number)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
