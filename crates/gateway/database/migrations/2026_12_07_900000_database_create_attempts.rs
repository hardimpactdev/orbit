//! Each database connection records the tag its create puts on the owner login it makes. Destroy drops only an owner
//! that carries this tag and the databases that owner holds; any other holder of a name stays. Only an addition.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE database_connections ADD COLUMN create_attempt TEXT")
        .statement()
        .await?;
    Ok(())
}
