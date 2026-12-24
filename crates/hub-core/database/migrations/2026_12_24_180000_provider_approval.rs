use laravel::db::Transaction;

use crate::db::provider_approval::Approval;

/// The approved provider CLIs, held here instead of following each Hub build. Nothing recorded what an existing fleet
/// ran before this table, and this build may already approve other versions. So the record starts without a set, and the
/// rollout reads the baseline from the machines. A fleet without machines starts from this build's Core YAML.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE provider_approval (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            record TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    let machines: i64 = tx
        .query("SELECT COUNT(*) FROM nodes WHERE agent = 1")
        .scalar()
        .await?
        .unwrap_or_default();
    let record = if machines == 0 {
        Approval::new_fleet()
    } else {
        Approval::default()
    };
    tx.query("INSERT INTO provider_approval (id, record) VALUES (1, ?1)")
        .bind(serde_json::to_string(&record).map_err(|e| laravel::Error::msg(e.to_string()))?)
        .statement()
        .await?;
    Ok(())
}
