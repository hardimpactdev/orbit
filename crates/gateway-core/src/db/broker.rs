//! The Hub's persisted NATS broker address settings: one row naming who owns the broker, the URL the Hub dials and the
//! URL agents are told to dial.
//!
//! The two URLs stay split because a Hub that hosts the broker dials it on loopback while agents reach it over
//! WireGuard. The row holds addresses only: no credentials, no seeds (`ORBIT_NATS_SEED` stays in the environment), and
//! nothing about `ORBIT_REALTIME_URL`, which API clients use and [`crate::nats_config`] owns.
//!
//! The Gateway reads the row before it connects to NATS, which is before it migrates the database, so [`read_stored`]
//! opens the file read-only on its own and treats a missing file or table like a missing row. [`get`] and [`put`] run
//! on the Gateway's connection once it has migrated.

use std::path::Path;

use super::{Result, sql};

/// The singleton table.
pub const TABLE: &str = "hub_broker_settings";

/// The table's schema, applied by the `hub_broker_settings` migration.
pub const CREATE_TABLE: &str = "CREATE TABLE hub_broker_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    owner TEXT NOT NULL,
    hub_url TEXT NOT NULL,
    agent_url TEXT NOT NULL,
    updated_at TEXT NOT NULL
)";

/// Who runs the NATS broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerOwner {
    /// The Hub's host runs the broker beside the Gateway, as every env-only deployment does.
    Hub,
    /// The broker runs apart from the Hub; the Hub only dials it.
    External,
}

impl BrokerOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::External => "external",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "hub" => Some(Self::Hub),
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

/// A valid broker settings record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerSettings {
    owner: BrokerOwner,
    hub_url: String,
    agent_url: String,
}

impl BrokerSettings {
    /// Checks both URLs the way their clients parse them.
    ///
    /// # Errors
    /// Names the field and what a valid value looks like.
    pub fn new(owner: BrokerOwner, hub_url: &str, agent_url: &str) -> anyhow::Result<Self> {
        check_url("hub_url", hub_url)?;
        check_url("agent_url", agent_url)?;
        Ok(Self {
            owner,
            hub_url: hub_url.to_owned(),
            agent_url: agent_url.to_owned(),
        })
    }

    pub fn owner(&self) -> BrokerOwner {
        self.owner
    }

    /// The URL the Hub dials.
    pub fn hub_url(&self) -> &str {
        &self.hub_url
    }

    /// The URL agents are told to dial.
    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    fn from_columns(owner: &str, hub_url: &str, agent_url: &str) -> anyhow::Result<Self> {
        let owner = BrokerOwner::parse(owner)
            .ok_or_else(|| anyhow::anyhow!("owner must be hub or external, not {owner:?}"))?;
        Self::new(owner, hub_url, agent_url)
    }
}

/// A NATS server URL as `async_nats` and the agent accept it, carrying no credentials.
fn check_url(field: &str, url: &str) -> anyhow::Result<()> {
    let scheme_ok = ["nats://", "tls://", "ws://", "wss://"]
        .iter()
        .any(|scheme| url.starts_with(scheme));
    let chars_ok = !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\'');
    let addr_ok = url
        .parse::<async_nats::ServerAddr>()
        .is_ok_and(|addr| !addr.host().is_empty() && addr.port() != 0);
    anyhow::ensure!(
        scheme_ok && chars_ok && addr_ok,
        "{field} must be a nats, tls, ws or wss URL with a host, such as nats://10.0.0.1:4222"
    );
    let credentials = url::Url::parse(url)
        .map(|parsed| !parsed.username().is_empty() || parsed.password().is_some())
        .unwrap_or(true);
    anyhow::ensure!(
        !credentials,
        "{field} must not carry credentials; the Hub authenticates with ORBIT_NATS_SEED"
    );
    Ok(())
}

/// Reads the record from the SQLite file at `path` without the Gateway's connection, before migrations run.
///
/// A missing file, a database without the table (one the Gateway has not migrated yet) and a table without the row all
/// answer `None`.
///
/// # Errors
/// Fails when the file cannot be read, or when the stored record is invalid; the error says how to correct it.
pub fn read_stored(path: &Path) -> anyhow::Result<Option<BrokerSettings>> {
    use rusqlite::{OpenFlags, OptionalExtension};

    if !path.exists() {
        return Ok(None);
    }
    let read = || -> rusqlite::Result<Option<(String, String, String)>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let table: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [TABLE],
            |row| row.get(0),
        )?;
        if !table {
            return Ok(None);
        }
        conn.query_row(
            "SELECT owner, hub_url, agent_url FROM hub_broker_settings WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
    };
    let Some((owner, hub_url, agent_url)) = read().map_err(|err| {
        anyhow::anyhow!(
            "read the stored NATS broker settings from {}: {err}",
            path.display()
        )
    })?
    else {
        return Ok(None);
    };
    BrokerSettings::from_columns(&owner, &hub_url, &agent_url)
        .map(Some)
        .map_err(|err| {
            anyhow::anyhow!(
                "the stored NATS broker settings ({TABLE} in {}) are invalid: {err:#}. Correct the row, or delete it to \
                 use ORBIT_NATS_URL and ORBIT_AGENT_NATS_URL",
                path.display()
            )
        })
}

/// The record on the Gateway's connection.
pub async fn get() -> Result<Option<BrokerSettings>> {
    let Some(row) = sql("SELECT owner, hub_url, agent_url FROM hub_broker_settings WHERE id = 1")?
        .select_one()
        .await?
    else {
        return Ok(None);
    };
    BrokerSettings::from_columns(
        &row.try_get::<String>(0)?,
        &row.try_get::<String>(1)?,
        &row.try_get::<String>(2)?,
    )
    .map(Some)
    .map_err(|err| laravel::Error::msg(format!("stored NATS broker settings: {err:#}")))
}

/// Stores the record. The Gateway resolves its broker at startup, so a new record applies from its next start.
pub async fn put(settings: &BrokerSettings) -> Result<()> {
    sql("INSERT INTO hub_broker_settings (id, owner, hub_url, agent_url, updated_at) VALUES (1, ?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET owner = excluded.owner, hub_url = excluded.hub_url,
             agent_url = excluded.agent_url, updated_at = excluded.updated_at")?
    .bind(settings.owner.as_str())
    .bind(settings.hub_url.as_str())
    .bind(settings.agent_url.as_str())
    .bind(super::ts(chrono::Utc::now()))
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(dir: &tempfile::TempDir, statements: &[&str]) -> std::path::PathBuf {
        let path = dir.path().join("orbit.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        for statement in statements {
            conn.execute_batch(statement).unwrap();
        }
        path
    }

    const SPLIT: &str = "INSERT INTO hub_broker_settings VALUES
        (1, 'external', 'nats://127.0.0.1:4322', 'nats://10.8.0.1:4322', '2026-12-18 12:00:00+00:00')";

    #[test]
    fn a_missing_file_or_table_reads_like_a_missing_row() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_stored(&dir.path().join("absent.db")).unwrap(), None);
        assert!(
            !dir.path().join("absent.db").exists(),
            "the read creates no file"
        );

        let unmigrated = database(&dir, &["CREATE TABLE nodes (name TEXT)"]);
        assert_eq!(read_stored(&unmigrated).unwrap(), None);
    }

    #[test]
    fn a_migrated_database_answers_its_row_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(&dir, &[CREATE_TABLE]);
        assert_eq!(read_stored(&path).unwrap(), None);

        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(SPLIT).unwrap();
        let stored = read_stored(&path).unwrap().unwrap();
        assert_eq!(stored.owner(), BrokerOwner::External);
        assert_eq!(stored.hub_url(), "nats://127.0.0.1:4322");
        assert_eq!(stored.agent_url(), "nats://10.8.0.1:4322");
    }

    #[test]
    fn invalid_stored_values_fail_with_an_actionable_error() {
        for (owner, hub, agent, field) in [
            (
                "hub",
                "http://127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "hub_url",
            ),
            (
                "hub",
                "nats://127.0.0.1:4222",
                "nats://a b:4222",
                "agent_url",
            ),
            (
                "hub",
                "nats://user:pass@127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "credentials",
            ),
            (
                "hub",
                "nats://127.0.0.1:4222",
                "nats://token@10.8.0.1:4222",
                "credentials",
            ),
            (
                "somebody",
                "nats://127.0.0.1:4222",
                "nats://10.8.0.1:4222",
                "owner",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = database(&dir, &[CREATE_TABLE]);
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute(
                    "INSERT INTO hub_broker_settings VALUES (1, ?1, ?2, ?3, '')",
                    [owner, hub, agent],
                )
                .unwrap();
            let err = format!("{:#}", read_stored(&path).unwrap_err());
            assert!(err.contains(field), "{err}");
            assert!(err.contains("delete it to use ORBIT_NATS_URL"), "{err}");
            assert!(!err.contains("pass"), "{err}");
        }
    }

    /// The startup order: the Gateway resolves its broker before it migrates, so the read sees a fresh database first
    /// and, after the real migrations and a stored record, the record, while the Gateway's own WAL connection is open.
    #[test]
    fn the_pre_connect_read_follows_the_real_migrations() {
        use laravel::crypt::{Cipher, Encrypter};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        assert_eq!(read_stored(&path).unwrap(), None);
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let app = crate::testing::file_builder(&path, &key, agent).create();
        laravel::testing::__run(app.scope(async || {
            assert_eq!(get().await.ok(), None, "no table before migrations");
            assert_eq!(
                read_stored(&path).unwrap(),
                None,
                "an unmigrated database reads like no row"
            );
            crate::app::migrate().await.unwrap();
            assert_eq!(
                read_stored(&path).unwrap(),
                None,
                "a migrated database without a row"
            );
            let settings = BrokerSettings::new(
                BrokerOwner::External,
                "nats://127.0.0.1:4322",
                "nats://10.8.0.1:4323",
            )
            .unwrap();
            put(&settings).await.unwrap();
            assert_eq!(read_stored(&path).unwrap(), Some(settings));
        }));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_migrated_table_stores_one_record() {
        assert_eq!(get().await.unwrap(), None);
        let first = BrokerSettings::new(
            BrokerOwner::Hub,
            "nats://127.0.0.1:4222",
            "nats://10.8.0.1:4222",
        )
        .unwrap();
        put(&first).await.unwrap();
        let moved = BrokerSettings::new(
            BrokerOwner::External,
            "tls://broker.orbit:4222",
            "tls://broker.orbit:4222",
        )
        .unwrap();
        put(&moved).await.unwrap();
        assert_eq!(get().await.unwrap(), Some(moved));
        let columns =
            sql("SELECT group_concat(name, ',') FROM pragma_table_info('hub_broker_settings')")
                .unwrap()
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            columns, "id,owner,hub_url,agent_url,updated_at",
            "addresses only, no secrets"
        );
    }
}
