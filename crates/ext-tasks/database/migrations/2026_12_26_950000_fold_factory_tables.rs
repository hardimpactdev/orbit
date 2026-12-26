use laravel::db::Transaction;

/// Tasks holds everything the Factory did, so its tables take Tasks' names and none of the Factory's stays.
///
/// - `task_pull_state`, `task_main_repairs` and `task_first_ci` replaced three tables, which nothing has read since.
/// - `auto_merge` and `maintenance` join `task_project_settings`, each Project with the values it had and `off` where it
///   had none. The retired agent columns keep their values, and a Project that never had any leaves them empty.
/// - The other four tables keep their rows under a new name.
/// - `tasks.deploy_release_id` names a Hub release `hub_release:<id>`, as its record is now called.
///
/// Forward only: an earlier release does not find these tables.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "DROP TABLE IF EXISTS factory_pull_state",
        "DROP TABLE IF EXISTS factory_main_repairs",
        "DROP TABLE IF EXISTS factory_first_ci",
        "ALTER TABLE task_project_settings RENAME TO task_project_settings_before_factory",
        "CREATE TABLE task_project_settings (
            project_id        INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            implementer_agent TEXT,
            reviewer_agent    TEXT,
            auto_merge        TEXT NOT NULL DEFAULT 'off' CHECK (auto_merge IN ('on', 'off')),
            maintenance       TEXT NOT NULL DEFAULT 'off' CHECK (maintenance IN ('on', 'off')),
            updated_at        TEXT NOT NULL
        )",
        "INSERT INTO task_project_settings
            (project_id, implementer_agent, reviewer_agent, auto_merge, maintenance, updated_at)
         SELECT t.project_id, t.implementer_agent, t.reviewer_agent,
            COALESCE(f.auto_merge, 'off'), COALESCE(f.maintenance, 'off'), t.updated_at
         FROM task_project_settings_before_factory t
         LEFT JOIN factory_project_settings f ON f.project_id = t.project_id
         UNION ALL
         SELECT f.project_id, NULL, NULL, f.auto_merge, f.maintenance, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM factory_project_settings f
         WHERE f.project_id NOT IN (SELECT project_id FROM task_project_settings_before_factory)",
        "DROP TABLE task_project_settings_before_factory",
        "DROP TABLE factory_project_settings",
        "ALTER TABLE factory_dependency_merges RENAME TO task_dependency_merges",
        "ALTER TABLE factory_project_observations RENAME TO task_project_observations",
        "ALTER TABLE factory_maintenance_rounds RENAME TO task_maintenance_rounds",
        "DROP INDEX factory_maintenance_rounds_active",
        "CREATE UNIQUE INDEX task_maintenance_rounds_active
         ON task_maintenance_rounds (project_id) WHERE finished_at IS NULL",
        "ALTER TABLE factory_ci_places RENAME TO task_ci_places",
        "UPDATE tasks SET deploy_release_id = 'hub_release:' || substr(deploy_release_id, 17)
         WHERE deploy_release_id GLOB 'gateway_release:*'",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
