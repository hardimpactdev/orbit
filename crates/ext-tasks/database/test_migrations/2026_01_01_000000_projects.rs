//! The core `projects` columns the extension reads, for the crate's own tests. The Gateway's baseline creates the
//! real table.

use laravel::db::AnyTransaction;

#[expect(unreachable_pub, reason = "the migrations! macro calls it from its own module")]
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE projects (
        id            INTEGER PRIMARY KEY,
        name          TEXT NOT NULL,
        slug          TEXT NOT NULL UNIQUE,
        code          TEXT NOT NULL UNIQUE,
        source_access TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
