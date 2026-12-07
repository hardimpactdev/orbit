//! Live events from the publish hook (`orbit_extension::live`): the profile an event is for (NULL: every client). A
//! hook event carries its data in `snapshot`. Only an addition, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE record_events ADD COLUMN profile INTEGER")
        .statement()
        .await?;
    Ok(())
}
