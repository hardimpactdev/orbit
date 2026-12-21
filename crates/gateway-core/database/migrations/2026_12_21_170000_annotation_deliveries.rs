use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE annotations ADD COLUMN screenshot_state TEXT NOT NULL DEFAULT 'none'
              CHECK (screenshot_state IN ('none','expected','stored','missing'))",
    )
    .statement()
    .await?;
    tx.query(
        "UPDATE annotations SET screenshot_state = 'stored'
              WHERE id IN (SELECT annotation_id FROM annotation_assets)",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE annotation_deliveries (
        annotation_id INTEGER PRIMARY KEY REFERENCES annotations (id) ON DELETE CASCADE,
        revision INTEGER NOT NULL,
        environment_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('waiting_screenshot','ready','delivered','failed')),
        last_error TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
