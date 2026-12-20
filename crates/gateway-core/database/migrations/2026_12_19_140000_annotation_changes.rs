use laravel::db::Transaction;

/// The Hub annotation change cursor (`db::annotations`): what lets a client refresh one owner thread's annotations
/// from where it last read instead of reading them all again.
///
/// `annotation_change_cursor` holds one row. `head` is the last change sequence handed out; every write that changes
/// what an owner thread sees takes the next one in its own transaction, so the sequence advances exactly when the
/// change commits. `floor` is the highest sequence pruned: changes at or below it are gone, so a cursor below it can
/// no longer be answered with changes and the read answers the whole list again. `key` is random, made once, and keys
/// the scope fingerprint a cursor carries, so the fingerprint names nothing a caller cannot already see.
///
/// `annotation_changes` keeps one row per owner thread a change touched: an intake, claim, release, completion,
/// screenshot or removal touches its owner; a reassignment touches the old owner and the new one; deleting a Project or
/// an Instance touches the owner of each of its annotations. A row names the annotation and its Project only, never what changed:
/// a refresh reads the annotation as it is now, through the caller's own visibility. Rows older than the retention
/// window are pruned as new changes are written.
///
/// Additive only: a Hub rolled back to the previous release leaves the tables unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE annotation_change_cursor (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            head INTEGER NOT NULL CHECK (head >= 0),
            floor INTEGER NOT NULL CHECK (floor >= 0 AND floor <= head),
            key TEXT NOT NULL
        )",
        "INSERT INTO annotation_change_cursor (id, head, floor, key) VALUES (1, 0, 0, lower(hex(randomblob(16))))",
        "CREATE TABLE annotation_changes (
            seq INTEGER PRIMARY KEY,
            annotation_id INTEGER NOT NULL,
            project_id INTEGER NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            changed_at TEXT NOT NULL
        )",
        "CREATE INDEX annotation_changes_owner ON annotation_changes (owner_environment_id, owner_thread_id, seq)",
        "CREATE INDEX annotation_changes_time ON annotation_changes (changed_at)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
