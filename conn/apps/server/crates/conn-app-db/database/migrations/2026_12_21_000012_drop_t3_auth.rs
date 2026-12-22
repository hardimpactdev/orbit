use laravel::db::Transaction;

#[expect(
    unreachable_pub,
    reason = "laravel::db::migrations! requires pub fn migrate inside its generated private module"
)]
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    laravel::db::query!(tx, "DELETE FROM auth_sessions WHERE t3_signed = 1").statement().await?;
    laravel::db::query!(tx, "ALTER TABLE auth_sessions DROP COLUMN t3_signed").statement().await?;
    laravel::db::query!(tx, "DELETE FROM pairing_links WHERE t3 = 1").statement().await?;
    laravel::db::query!(tx, "ALTER TABLE pairing_links DROP COLUMN t3").statement().await?;
    laravel::db::query!(tx, "DROP TABLE auth_spent_t3_pairings").statement().await?;
    Ok(())
}
