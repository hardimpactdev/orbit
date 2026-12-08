//! Records whether a database's create adopted its owner login (an Instance's shared owner that an earlier, succeeded
//! create proved) instead of making it. Destroy accepts an untagged owner only for such a database.
//!
//! Existing Instance-owned rows whose owner an earlier row on the same server already holds were created as shared
//! owners, so they are marked adopted.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE database_connections ADD COLUMN owner_adopted INTEGER NOT NULL DEFAULT 0",
        "UPDATE database_connections SET owner_adopted = 1
         WHERE owner_instance_id IS NOT NULL AND driver <> 'redis'
           AND EXISTS (SELECT 1 FROM database_connections e
                       WHERE e.server_id = database_connections.server_id
                         AND e.username = database_connections.username
                         AND e.id < database_connections.id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
