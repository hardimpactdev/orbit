//! Encrypts the secrets the baseline stored as plain text, with `APP_KEY`, in the format
//! laravel-rust's `Encrypted<T>` reads: database passwords, WebSocket app secrets, Instance `.env`
//! values, and the Process and Project process specs that hold environment values.
//!
//! The schema does not change. The values do: a Gateway older than this migration cannot read them.

use laravel::db::AnyTransaction;

/// (select `rowid, value`, update `value` by rowid) for each secret column.
const COLUMNS: [(&str, &str); 6] = [
    (
        "SELECT rowid, password FROM database_connections",
        "UPDATE database_connections SET password = ?2 WHERE rowid = ?1",
    ),
    (
        "SELECT rowid, password FROM database_users",
        "UPDATE database_users SET password = ?2 WHERE rowid = ?1",
    ),
    (
        "SELECT rowid, secret FROM websocket_apps",
        "UPDATE websocket_apps SET secret = ?2 WHERE rowid = ?1",
    ),
    (
        "SELECT rowid, value FROM instance_environment",
        "UPDATE instance_environment SET value = ?2 WHERE rowid = ?1",
    ),
    (
        "SELECT rowid, spec FROM processes",
        "UPDATE processes SET spec = ?2 WHERE rowid = ?1",
    ),
    (
        "SELECT rowid, spec FROM project_processes",
        "UPDATE project_processes SET spec = ?2 WHERE rowid = ?1",
    ),
];

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for (select, update) in COLUMNS {
        let rows = tx.query(select).select().await?;
        for row in rows {
            let rowid: i64 = row.try_get(0)?;
            let plain: String = row.try_get(1)?;
            // A spec's JSON text encrypts as the JSON `Encrypted<serde_json::Value>` decrypts.
            let encrypted = laravel::crypt::encrypt_string(&plain)?;
            tx.query(update)
                .bind(rowid)
                .bind(encrypted)
                .update()
                .await?;
        }
    }
    Ok(())
}
