//! Removes the development-server environment planning once stored in Instance Process specs. The projection now
//! renders with the unit, but a stored `DEV_SERVER_ORIGIN` or `VITE_APP_URL` counts as the Process's own value and
//! wins, so a preset Process kept its old domain for good. Each changed Process's unit renders again on its next wake,
//! start or restart.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    crate::db::processes::remove_stored_projections_tx(tx).await?;
    Ok(())
}
