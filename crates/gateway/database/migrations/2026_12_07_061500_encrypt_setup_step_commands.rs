//! Encrypts the setup step commands the earlier migrations stored as plain text, with `APP_KEY`, in the format
//! laravel-rust's `Encrypted<String>` reads. A step command may hold a secret, as a dev deploy or teardown step's does.
//!
//! The schema does not change. The values do: a Gateway older than this migration cannot read them.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let rows = tx
        .query("SELECT rowid, command FROM project_setup_steps")
        .select()
        .await?;
    for row in rows {
        let rowid: i64 = row.try_get(0)?;
        let plain: String = row.try_get(1)?;
        tx.query("UPDATE project_setup_steps SET command = ?2 WHERE rowid = ?1")
            .bind(rowid)
            .bind(laravel::crypt::encrypt_string(&plain)?)
            .update()
            .await?;
    }
    Ok(())
}
