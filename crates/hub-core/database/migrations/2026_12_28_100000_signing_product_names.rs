use laravel::db::Transaction;

/// The products automatic macOS signing recorded under a former name, each with its present one.
const PRODUCTS: [(&str, &str); 3] = [
    ("agent-station", "conn-server"),
    ("darwin-technician", "darwin-agent"),
    ("commander", "conn"),
];

/// For a product's former name `?1` and its present name `?2`. Only Orbit's own releases carry these names as products: a
/// configured pipeline of another repository may have one as its id, and keeps it with everything recorded under it.
const RENAMES: [&str; 4] = [
    // A commit goes on under the replay name its first signing had. Its retained output, its replay keys and what is left
    // of its retries are bound to that name, so another CI attempt replays, refuses or retries as before.
    "INSERT OR IGNORE INTO macos_signing_replay_names (product, source_commit, name)
     SELECT ?2, json_extract(o.params, '$.source_commit'), ?1
     FROM operation_idempotency_keys k JOIN operations o ON o.id = k.operation_id
     WHERE k.scope = 'macos.app_sign'
       AND k.key GLOB 'auto:' || ?1 || ':' || json_extract(o.params, '$.source_commit') || '*'
       AND json_extract(o.params, '$.repository') = 'hardimpactdev/orbit'",
    // A retry before the signing Operation exists is counted in the audit alone.
    "INSERT OR IGNORE INTO macos_signing_replay_names (product, source_commit, name)
     SELECT ?2, json_extract(properties, '$.source_commit'), ?1
     FROM activities
     WHERE command = 'hub:auto-signing:reconcile' AND target_type = 'macos_signing'
       AND json_extract(properties, '$.product') = ?1
       AND json_extract(properties, '$.repository') = 'hardimpactdev/orbit'
       AND json_extract(properties, '$.workflow_path') = '.github/workflows/ci.yml'
       AND json_extract(properties, '$.source_commit') IS NOT NULL",
    // Signing reads the audit for the newest settled run of each product, and for the provenance of the Orbit Agent that
    // signs. The replay key an audit names stays as it was recorded.
    "UPDATE activities
     SET properties = json_set(properties, '$.product', ?2),
         target_id = CASE WHEN target_id GLOB ?1 || ':*' THEN ?2 || substr(target_id, length(?1) + 1)
                     ELSE target_id END
     WHERE command = 'hub:auto-signing:reconcile' AND target_type = 'macos_signing'
       AND json_extract(properties, '$.product') = ?1
       AND json_extract(properties, '$.repository') = 'hardimpactdev/orbit'
       AND json_extract(properties, '$.workflow_path') = '.github/workflows/ci.yml'",
    // A configured pipeline with a product's id stands for that product, which signs it. It keeps its package.
    "UPDATE OR IGNORE release_pipelines
     SET id = ?2,
         config_json = json_set(config_json, '$.id', ?2,
                                '$.package', coalesce(json_extract(config_json, '$.package'), ?1))
     WHERE id = ?1 AND lower(repository) = 'hardimpactdev/orbit'",
];

/// Gives what automatic macOS signing recorded about Orbit's own products their present names, and records which commits
/// have replay keys under a former one.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE macos_signing_replay_names (
            product TEXT NOT NULL,
            source_commit TEXT NOT NULL,
            name TEXT NOT NULL,
            PRIMARY KEY (product, source_commit)
        )",
    )
    .statement()
    .await?;
    for (former, present) in PRODUCTS {
        for rename in RENAMES {
            tx.query(rename)
                .bind(former)
                .bind(present)
                .statement()
                .await?;
        }
    }
    Ok(())
}
