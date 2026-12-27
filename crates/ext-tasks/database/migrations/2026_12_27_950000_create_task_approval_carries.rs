use laravel::db::Transaction;

/// An independent approval that Orbit carried from the head it names to a later head of the same pull request, or that it
/// refused to carry there. Each row is one Git proof between two exact heads. It keeps what the proof was made from and
/// the review handoff it belongs to, which stays the only review receipt: a carried approval is never a review.
///
/// `source` says how the head came to the pull request: `delivery` for a checked delivery Orbit published, `push` for one
/// that GitHub already showed. `kind` is `merge` or `rebase` for a proven update; otherwise `refusal` says why nothing was
/// proven, so the same two heads are never proven twice.
///
/// `task_handoffs.objectives_sha256` keeps which objectives a review assessed. It stays null for a receipt from before
/// this column, and such an approval is never carried.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_handoffs ADD COLUMN objectives_sha256 TEXT",
        "CREATE TABLE task_approval_carries (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id           INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request      INTEGER NOT NULL,
            review_handoff_id INTEGER NOT NULL REFERENCES task_handoffs (id) ON DELETE CASCADE,
            objectives_sha256 TEXT NOT NULL,
            source            TEXT NOT NULL CHECK (source IN ('delivery', 'push')),
            approved_head     TEXT NOT NULL,
            previous_head     TEXT NOT NULL,
            candidate_head    TEXT NOT NULL,
            target_branch     TEXT NOT NULL,
            kind              TEXT CHECK (kind IN ('merge', 'rebase')),
            approved_base     TEXT,
            candidate_base    TEXT,
            target_head       TEXT,
            refusal           TEXT,
            created_at        TEXT NOT NULL,
            CHECK ((kind IS NULL) = (refusal IS NOT NULL)),
            CHECK (kind IS NULL OR (approved_base IS NOT NULL AND candidate_base IS NOT NULL AND target_head IS NOT NULL)),
            UNIQUE (task_id, candidate_head, review_handoff_id)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
