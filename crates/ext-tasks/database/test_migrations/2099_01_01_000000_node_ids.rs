//! The nodes the crate's own tests place tasks on, and the tables that name them as the Hub's `node_ids` migration leaves
//! them.

use laravel::db::Transaction;

/// The first one is where an Instance is unless a test says otherwise.
const NODES: [&str; 12] = [
    "linux-1", "nick", "mini", "dev", "mac-1", "nick-vm", "n", "build", "studio", "second", "other",
    "loft",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    orbit_extension::testing::reference_node_ids(tx).await?;
    for (number, name) in (1..).zip(NODES) {
        tx.query("INSERT INTO nodes (id, name) VALUES (printf('00000000-0000-4000-8000-%012d', ?1), ?2)")
            .bind(number)
            .bind(name)
            .statement()
            .await?;
    }
    Ok(())
}
