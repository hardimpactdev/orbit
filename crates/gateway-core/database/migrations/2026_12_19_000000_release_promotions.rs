use laravel::db::Transaction;

/// Verified `orbit-release-manifest/1` candidates the Hub promoted, stored as their exact bytes (the
/// promotion digest is their SHA-256) with the compatibility evidence they bind, and the single active
/// promotion pointer with its generation and the previous known-good promotion kept for rollback.
///
/// A stored manifest never changes. The pointer moves only from the predecessor a candidate binds, so
/// concurrent or stale promotions cannot both advance it. Additive only: a Gateway rolled back to the
/// previous release ignores both tables.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE release_manifests (
            sha256          TEXT PRIMARY KEY CHECK (length(sha256) = 64),
            manifest        TEXT NOT NULL,
            evidence_sha256 TEXT NOT NULL CHECK (length(evidence_sha256) = 64),
            evidence        TEXT NOT NULL,
            version         TEXT NOT NULL,
            source_commit   TEXT NOT NULL CHECK (length(source_commit) = 40),
            previous_sha256 TEXT REFERENCES release_manifests (sha256),
            verified_at     TEXT NOT NULL
        )",
        "CREATE TRIGGER release_manifests_immutable BEFORE UPDATE ON release_manifests
            BEGIN SELECT RAISE(ABORT, 'release_manifest.immutable'); END",
        "CREATE TABLE release_promotion (
            id              INTEGER PRIMARY KEY CHECK (id = 1),
            active_sha256   TEXT NOT NULL REFERENCES release_manifests (sha256),
            rollback_sha256 TEXT REFERENCES release_manifests (sha256),
            generation      INTEGER NOT NULL CHECK (generation >= 1),
            promoted_at     TEXT NOT NULL,
            CHECK (rollback_sha256 IS NULL OR rollback_sha256 <> active_sha256)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
