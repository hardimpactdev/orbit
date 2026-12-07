//! Production Instances: an Instance's kind (`development` or `production`), the development Instance a production one
//! was cloned from, and what its node reads back after each release (`release_live`, `release_old`, the live
//! release's artifact). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE instances ADD COLUMN kind TEXT NOT NULL DEFAULT 'development'",
        "ALTER TABLE instances ADD COLUMN candidate_instance_id INTEGER",
        "ALTER TABLE instances ADD COLUMN release_live TEXT",
        "ALTER TABLE instances ADD COLUMN release_old TEXT",
        "ALTER TABLE instances ADD COLUMN release_artifact TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
