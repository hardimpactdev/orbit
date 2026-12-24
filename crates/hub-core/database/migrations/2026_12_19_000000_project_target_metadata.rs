use laravel::db::Transaction;

/// A Project's canonical `external_domains` and `app_bundle_ids`: the external website hostnames and native
/// application bundle IDs whose captures belong to it during annotation target resolution.
///
/// Each value is stored in its canonical lowercase form (`validation::project_target`), once per Project; deleting the
/// Project deletes its values. Two Projects may declare the same value, so a lookup by value (each table's value index)
/// can answer several Projects and resolution reports the ambiguity instead of picking one.
///
/// Additive only: a Gateway rolled back to the previous release leaves both tables unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE project_external_domains (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            domain TEXT NOT NULL CHECK (domain <> '' AND domain = lower(domain)),
            PRIMARY KEY (project_id, domain)
        )",
        "CREATE INDEX project_external_domains_domain ON project_external_domains (domain)",
        "CREATE TABLE project_app_bundle_ids (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            bundle_id TEXT NOT NULL CHECK (bundle_id <> '' AND bundle_id = lower(bundle_id)),
            PRIMARY KEY (project_id, bundle_id)
        )",
        "CREATE INDEX project_app_bundle_ids_bundle_id ON project_app_bundle_ids (bundle_id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
