//! A Tool's version constraint: a Composer range its installed version and apt's candidate must meet, as Orbit keeps it in
//! `tools.version_constraint`. Only an addition, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tools ADD COLUMN version_constraint TEXT")
        .statement()
        .await?;
    Ok(())
}
