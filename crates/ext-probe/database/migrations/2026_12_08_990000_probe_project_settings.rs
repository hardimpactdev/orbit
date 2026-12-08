use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE probe_project_settings (
            project_id INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE RESTRICT,
            value TEXT NOT NULL
        )",
    )
    .statement()
    .await
    .map(|_| ())
}
