//! A Tool's last installed and confirmed intent: what a rolled-back update puts back even after an earlier failed
//! update overwrote `desired_version` and `release`. Only an addition, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tools ADD COLUMN confirmed_intent TEXT")
        .statement()
        .await?;
    Ok(())
}
