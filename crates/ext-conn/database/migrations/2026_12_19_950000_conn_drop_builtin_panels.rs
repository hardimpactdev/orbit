//! Conn no longer ships built-in panels, so stored profiles lose their `driver: "builtin"` panel rows. Each changed
//! profile's `panels` section and document version advance in this migration's transaction, so bound devices refresh.
//! Orbit rows, other sections, fields Conn added and node bindings stay as they were; a profile without such rows is
//! not touched.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::legacy::drop_stored_builtin_panels(tx).await?;
    Ok(())
}
