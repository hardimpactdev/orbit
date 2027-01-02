use laravel::db::Transaction;

/// What the public advisories say about the places that have an affected component. An earlier release neither reads nor writes any of
/// it.
///
/// - `task_advisories` is one advisory, whatever its names. `task_advisory_names` has every ID and explicit alias of it.
/// - `task_advisory_records` has, as JSON, what one published record says of one package, the same for every place.
/// - `task_advisory_findings` is one advisory at one place: a Project's default branch, an Instance or a node. `components` are, as JSON,
///   the observed packages that it affects or last affected, and `evidence` what the last match that saw it was made from. It is closed
///   while `closed_at` is set, and the same row opens again.
/// - `task_advisory_changes` only grows: what changed in a record, and what became of a finding.
/// - `task_advisory_places` has what each place was last matched with, so that it is matched again once that is something else.
///   `uncovered` has, as JSON, an entry for each of its packages that nothing could be compared with: the Tool, or `null` for any other.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE task_advisories (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            created_at TEXT NOT NULL
        )",
        "CREATE TABLE task_advisory_names (
            name TEXT PRIMARY KEY,
            advisory_id INTEGER NOT NULL REFERENCES task_advisories (id) ON DELETE CASCADE
        )",
        "CREATE INDEX task_advisory_names_of ON task_advisory_names (advisory_id)",
        "CREATE TABLE task_advisory_records (
            record TEXT NOT NULL,
            package TEXT NOT NULL,
            advisory_id INTEGER NOT NULL REFERENCES task_advisories (id) ON DELETE CASCADE,
            facts TEXT NOT NULL,
            PRIMARY KEY (record, package)
        )",
        "CREATE INDEX task_advisory_records_of ON task_advisory_records (advisory_id)",
        "CREATE TABLE task_advisory_findings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            advisory_id INTEGER NOT NULL REFERENCES task_advisories (id) ON DELETE CASCADE,
            project_id INTEGER REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER REFERENCES instances (id) ON DELETE CASCADE,
            node_id TEXT REFERENCES nodes (id) ON DELETE CASCADE,
            components TEXT NOT NULL,
            evidence TEXT NOT NULL,
            first_seen_at TEXT NOT NULL,
            last_seen_at TEXT NOT NULL,
            closed_at TEXT,
            closed_reason TEXT,
            CHECK ((project_id IS NOT NULL) + (instance_id IS NOT NULL) + (node_id IS NOT NULL) = 1),
            UNIQUE (project_id, advisory_id),
            UNIQUE (instance_id, advisory_id),
            UNIQUE (node_id, advisory_id)
        )",
        "CREATE INDEX task_advisory_findings_of ON task_advisory_findings (advisory_id)",
        "CREATE TABLE task_advisory_changes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            advisory_id INTEGER NOT NULL REFERENCES task_advisories (id) ON DELETE CASCADE,
            finding_id INTEGER REFERENCES task_advisory_findings (id) ON DELETE CASCADE,
            record TEXT,
            package TEXT,
            at TEXT NOT NULL,
            kind TEXT NOT NULL,
            before TEXT,
            after TEXT
        )",
        "CREATE INDEX task_advisory_changes_of ON task_advisory_changes (advisory_id, id)",
        "CREATE INDEX task_advisory_changes_at ON task_advisory_changes (finding_id)",
        "CREATE TABLE task_advisory_places (
            project_id INTEGER UNIQUE REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER UNIQUE REFERENCES instances (id) ON DELETE CASCADE,
            node_id TEXT UNIQUE REFERENCES nodes (id) ON DELETE CASCADE,
            matched TEXT,
            matched_at TEXT NOT NULL,
            is_current INTEGER NOT NULL,
            uncovered TEXT NOT NULL,
            CHECK ((project_id IS NOT NULL) + (instance_id IS NOT NULL) + (node_id IS NOT NULL) = 1)
        )",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
