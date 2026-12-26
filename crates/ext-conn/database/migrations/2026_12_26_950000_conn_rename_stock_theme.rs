//! Conn's stock theme is `conn`, so stored profiles that name it `t3-code` say so. Each changed profile's `appearance`
//! section and document version advance in this migration's transaction, so bound devices refresh. A profile without
//! the former ID is not touched.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    crate::legacy::rename_stored_stock_theme(tx).await?;
    Ok(())
}
