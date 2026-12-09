use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_agents ADD COLUMN usage TEXT",
        "ALTER TABLE task_agents ADD COLUMN line_diff TEXT",
        "CREATE TABLE model_prices (
            id INTEGER PRIMARY KEY,
            model TEXT NOT NULL,
            effective_from TEXT NOT NULL,
            input REAL NOT NULL,
            cached_input REAL NOT NULL,
            cache_creation REAL NOT NULL,
            output REAL NOT NULL,
            source_url TEXT,
            created_at TEXT NOT NULL,
            UNIQUE (model, effective_from)
        )",
        "INSERT INTO model_prices
            (model, effective_from, input, cached_input, cache_creation, output, source_url, created_at)
         VALUES
            ('gpt-6.2-sol', '2025-01-01T00:00:00.000000000Z', 2, 0.1, 2.5, 10,
             'https://developers.openai.com/api/docs/pricing', '2026-12-09T00:00:00Z'),
            ('claude-opus-5-5', '2025-01-01T00:00:00.000000000Z', 4, 0.2, 5, 20,
             'https://platform.claude.com/docs/en/about-claude/pricing', '2026-12-09T00:00:00Z')",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
