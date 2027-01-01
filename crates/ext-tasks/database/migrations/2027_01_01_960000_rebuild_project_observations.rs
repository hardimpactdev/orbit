use laravel::db::Transaction;

/// An observation belongs to a place: a Project's default branch, or one of its Instances (`instance_id`). Every recorded row is of a
/// Project.
///
/// - `pending_updates` and `pending_advisories` name a package by its `package_index` in `inventory.packages` of the same row. A
///   recorded finding whose package is not in that inventory names nothing any more, and is left out.
/// - `inventory` and the findings are `NULL` until a scan succeeds, which is not the same as none. `evidence` is `NULL` while the last
///   scan failed.
/// - `observed_at` is when the recorded inventory was read, and `refreshed_at` when the last scan ended, also one that failed. Neither
///   is known for a row from before this migration.
/// - `scan_seq` orders the scans by their start. Each takes the next one of `task_observation_scans`, so a slower older scan never
///   replaces what a newer one recorded.
/// - `release_id`, `lock_scope` and `runtime_evidence` are of an Instance.
///
/// An earlier release cannot record in this table. A release that does not stay takes it back (`maintenance::observe::undo`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_project_observations_next (
            id                 INTEGER PRIMARY KEY,
            project_id         INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            instance_id        INTEGER REFERENCES instances (id) ON DELETE CASCADE,
            source             TEXT NOT NULL,
            repository         TEXT,
            branch             TEXT,
            commit_sha         TEXT,
            release_id         TEXT,
            lock_scope         TEXT,
            runtime_evidence   TEXT,
            inventory          TEXT,
            pending_updates    TEXT,
            pending_advisories TEXT,
            evidence           TEXT,
            observed_at        TEXT,
            refreshed_at       TEXT,
            scan_seq           INTEGER NOT NULL DEFAULT 0
        )",
        "WITH packages AS MATERIALIZED (
            SELECT o.project_id, p.key AS package_index, p.value ->> 'ecosystem' AS ecosystem,
                p.value ->> 'name' AS name, p.value ->> 'version' AS version
            FROM task_project_observations o, json_each(o.inventory, '$.packages') p
         )
         INSERT INTO task_project_observations_next
            (project_id, source, repository, branch, commit_sha, inventory, pending_updates, pending_advisories, evidence)
         SELECT o.project_id, 'project', o.repository, o.branch, o.commit_sha, o.inventory,
            (SELECT json_group_array(json_object('package_index', p.package_index, 'latest', f.value ->> 'latest')
                ORDER BY p.package_index, f.key)
             FROM json_each(o.pending_updates) f JOIN packages p ON p.project_id = o.project_id
                AND p.ecosystem = f.value ->> 'ecosystem' AND p.name = f.value ->> 'name' AND p.version = f.value ->> 'version'),
            (SELECT json_group_array(json_object('package_index', p.package_index, 'id', f.value ->> 'id')
                ORDER BY p.package_index, f.key)
             FROM json_each(o.pending_advisories) f JOIN packages p ON p.project_id = o.project_id
                AND p.ecosystem = f.value ->> 'ecosystem' AND p.name = f.value ->> 'name' AND p.version = f.value ->> 'version'),
            o.evidence
         FROM task_project_observations o",
        "DROP TABLE task_project_observations",
        "ALTER TABLE task_project_observations_next RENAME TO task_project_observations",
        "CREATE UNIQUE INDEX task_project_observations_project
         ON task_project_observations (project_id) WHERE instance_id IS NULL",
        "CREATE UNIQUE INDEX task_project_observations_instance
         ON task_project_observations (instance_id) WHERE instance_id IS NOT NULL",
        "CREATE TABLE task_observation_scans (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            last_seq INTEGER NOT NULL
        )",
        "INSERT INTO task_observation_scans (id, last_seq) VALUES (1, 0)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
