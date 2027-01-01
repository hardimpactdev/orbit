//! Takes `2027_01_01_960000_rebuild_project_observations` back, for a release that does not stay (`hub_release::candidate`).

use laravel::db::Transaction;

/// The migration that this takes back.
pub const MIGRATION: &str = "2027_01_01_960000_rebuild_project_observations";

/// Gives the previous Hub the table it knows, where each finding has its whole package. That table has no place for an Instance, a
/// Project without a GitHub repository or one that was never read. The next upgrade observes those again.
const DOWN: [&str; 5] = [
    "CREATE TABLE task_project_observations_former (
        project_id         INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
        repository         TEXT NOT NULL,
        branch             TEXT NOT NULL,
        commit_sha         TEXT NOT NULL,
        inventory          TEXT NOT NULL,
        pending_updates    TEXT NOT NULL,
        pending_advisories TEXT NOT NULL,
        evidence           TEXT
    )",
    "INSERT INTO task_project_observations_former
     SELECT o.project_id, o.repository, o.branch, o.commit_sha, o.inventory,
        (SELECT json_group_array(json_insert(o.inventory -> ('$.packages[' || (f.value ->> 'package_index') || ']'),
            '$.latest', f.value ->> 'latest') ORDER BY f.key) FROM json_each(o.pending_updates) f),
        (SELECT json_group_array(json_insert(o.inventory -> ('$.packages[' || (f.value ->> 'package_index') || ']'),
            '$.id', f.value ->> 'id') ORDER BY f.key) FROM json_each(o.pending_advisories) f),
        o.evidence
     FROM task_project_observations o
     WHERE o.instance_id IS NULL AND o.repository IS NOT NULL AND o.inventory IS NOT NULL",
    "DROP TABLE task_project_observations",
    "ALTER TABLE task_project_observations_former RENAME TO task_project_observations",
    "DROP TABLE task_observation_scans",
];

/// Takes the migration back. Its record in `migrations` stays for the caller.
///
/// # Errors
///
/// Returns an error if the database refuses a statement.
pub async fn undo(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in DOWN {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
