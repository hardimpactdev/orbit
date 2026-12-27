//! Gave stored profiles the current ID of Conn's stock theme, `conn`. Every fleet has run it, so it changes nothing now;
//! it stays because their databases record its name.

use laravel::db::Transaction;

#[expect(clippy::unused_async, reason = "the migrator awaits every migration")]
pub(crate) async fn migrate(_tx: &mut Transaction<'_>) -> laravel::Result<()> {
    Ok(())
}
