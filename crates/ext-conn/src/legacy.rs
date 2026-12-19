//! Removes the panel rows of Conn's former built-in panels from stored profiles.
//!
//! Conn no longer ships built-in panels, and the `panels` section refuses a row whose `driver` is `builtin`. A profile
//! stored before keeps such rows until the `conn_drop_builtin_panels` migration runs this.

use chrono::{SecondsFormat, Utc};
use laravel::db::{Row, Transaction};
use serde_json::{Map, Value};

use crate::sections;

fn object(row: &Row, i: usize) -> laravel::Result<Option<Map<String, Value>>> {
    let text: String = row.try_get(i)?;
    Ok(match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    })
}

/// Removes the `builtin` panel rows from every stored profile in the caller's transaction. Each changed profile's
/// document version and `updated_at` advance with its `panels` section, as a patch would move them. A profile whose
/// stored columns are not JSON objects is left for the store to report. A failed query or write fails the migration,
/// and its transaction keeps none of the changes.
pub(crate) async fn drop_stored_builtin_panels(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false);
    let rows = tx
        .query("SELECT id, settings, settings_version, section_meta FROM conn_profiles ORDER BY id")
        .select()
        .await?;
    let mut changed = Vec::new();
    for row in &rows {
        let id: i64 = row.try_get(0)?;
        let version: i64 = row.try_get(2)?;
        let (Some(mut settings), Some(mut meta)) = (object(row, 1)?, object(row, 3)?) else {
            continue;
        };
        if sections::drop_builtin_panels(&mut settings, &mut meta, &now) {
            changed.push((id, settings, version + 1, meta));
        }
    }
    for (id, settings, version, meta) in &changed {
        tx.query(
            "UPDATE conn_profiles SET settings = ?2, settings_version = ?3, section_meta = ?4, updated_at = ?5
             WHERE id = ?1",
        )
        .bind(*id)
        .bind(Value::Object(settings.clone()).to_string())
        .bind(*version)
        .bind(Value::Object(meta.clone()).to_string())
        .bind(now.clone())
        .statement()
        .await?;
    }
    Ok(())
}
