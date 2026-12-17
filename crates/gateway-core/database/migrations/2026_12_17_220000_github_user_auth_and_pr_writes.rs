use laravel::db::Transaction;

/// Hub-owned GitHub user OAuth, optional encrypted personal auth for non-App projects,
/// per-device write grants (`github_node_grants`), and per-project PR actor setting (`projects.pr_actor`).
///
/// Every encrypted column lives inside a `CREATE TABLE` definition with an inline
/// `/* Encrypted<String> */` annotation so `db::secrets::assert_encrypted_columns_registered`
/// tracks it for `APP_KEY` rotation.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE github_app_oauth (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            client_id TEXT NOT NULL,
            client_secret TEXT /* Encrypted<String> */ NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE TABLE github_user_tokens (
            profile_id INTEGER PRIMARY KEY,
            github_login TEXT NOT NULL,
            github_user_id INTEGER NOT NULL,
            avatar_url TEXT,
            access_token TEXT /* Encrypted<String> */ NOT NULL,
            access_token_expires_at TEXT,
            refresh_token TEXT /* Encrypted<String> */,
            refresh_token_expires_at TEXT,
            generation INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL
        )",
        "CREATE INDEX github_user_tokens_github_user_id ON github_user_tokens (github_user_id)",
        "CREATE TABLE github_personal_tokens (
            profile_id INTEGER PRIMARY KEY,
            github_login TEXT NOT NULL,
            github_user_id INTEGER NOT NULL,
            avatar_url TEXT,
            token TEXT /* Encrypted<String> */ NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE TABLE github_oauth_states (
            state_hash TEXT PRIMARY KEY,
            profile_id INTEGER NOT NULL,
            caller_node TEXT NOT NULL,
            pkce_verifier TEXT /* Encrypted<String> */ NOT NULL,
            expires_at TEXT NOT NULL
        )",
        "CREATE INDEX github_oauth_states_expires_at ON github_oauth_states (expires_at)",
        "CREATE TABLE github_node_grants (
            node TEXT PRIMARY KEY
                REFERENCES nodes (name) ON DELETE CASCADE,
            can_write_github INTEGER NOT NULL DEFAULT 0 CHECK (can_write_github IN (0, 1)),
            updated_at TEXT NOT NULL
        )",
        "ALTER TABLE projects
         ADD COLUMN pr_actor TEXT NOT NULL DEFAULT 'github_app'
         CHECK (pr_actor IN ('github_app', 'personal'))",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
