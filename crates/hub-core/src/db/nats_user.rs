//! Which NATS user the Hub connects as, and which of its users its broker must admit.
//!
//! `ORBIT_NATS_SEED` derives two users: `orbit-nats-user:gateway`, which every Hub used, and `orbit-nats-user:hub`,
//! which replaces it. A rotation passes through [`Phase`] in order, one durable step at a time, so the broker always
//! admits a new user before the Hub connects with it and the former one for as long as the Hub may go back to it.
//! `orbit-hub hub-rename` is the only writer.
//!
//! The Hub reads the phase before it connects to NATS, which is before it migrates the database, so [`read_stored`]
//! opens the file on its own and treats a missing file, table or row as [`Phase::Legacy`].

use std::path::Path;

use super::{Result, sql};

/// The singleton table's schema, applied by the `hub_nats_user` migration.
pub const CREATE_TABLE: &str = "CREATE TABLE hub_nats_user (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    phase TEXT NOT NULL CHECK (phase IN ('legacy', 'admitted', 'active', 'retired')),
    updated_at TEXT NOT NULL
)";

/// How far the Hub's NATS user has rotated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    /// Only `orbit-nats-user:gateway` exists for the broker, and the Hub connects as it.
    #[default]
    Legacy,
    /// The broker admits both users; the Hub still connects as `orbit-nats-user:gateway`.
    Admitted,
    /// The broker admits both users; the Hub connects as `orbit-nats-user:hub`.
    Active,
    /// The broker admits only `orbit-nats-user:hub`. There is no way back.
    Retired,
}

impl Phase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Admitted => "admitted",
            Self::Active => "active",
            Self::Retired => "retired",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Legacy, Self::Admitted, Self::Active, Self::Retired]
            .into_iter()
            .find(|phase| phase.as_str() == value)
    }

    /// Whether the Hub connects as `orbit-nats-user:hub`.
    #[must_use]
    pub const fn connects_as_hub(self) -> bool {
        matches!(self, Self::Active | Self::Retired)
    }

    /// Whether the broker's authorization names `orbit-nats-user:hub`.
    #[must_use]
    pub const fn admits_hub(self) -> bool {
        !matches!(self, Self::Legacy)
    }

    /// Whether the broker's authorization names `orbit-nats-user:gateway`.
    #[must_use]
    pub const fn admits_legacy(self) -> bool {
        !matches!(self, Self::Retired)
    }
}

fn parse(value: &str) -> std::result::Result<Phase, String> {
    Phase::parse(value)
        .ok_or_else(|| format!("the stored NATS user phase {value:?} (hub_nats_user) is unknown"))
}

/// Reads the phase from the SQLite file at `path` without the Hub's connection, before migrations run.
///
/// # Errors
/// Fails when the file cannot be read or holds an unknown phase.
pub fn read_stored(path: &Path) -> anyhow::Result<Phase> {
    use rusqlite::{OpenFlags, OptionalExtension};

    if !path.exists() {
        return Ok(Phase::Legacy);
    }
    let read = || -> rusqlite::Result<Option<String>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let table: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'hub_nats_user')",
            [],
            |row| row.get(0),
        )?;
        if !table {
            return Ok(None);
        }
        conn.query_row("SELECT phase FROM hub_nats_user WHERE id = 1", [], |row| {
            row.get(0)
        })
        .optional()
    };
    let stored = read().map_err(|err| {
        anyhow::anyhow!(
            "read the Hub's NATS user phase from {}: {err}",
            path.display()
        )
    })?;
    stored.map_or(Ok(Phase::Legacy), |value| {
        parse(&value).map_err(anyhow::Error::msg)
    })
}

/// The phase on the Hub's connection.
pub async fn get() -> Result<Phase> {
    match sql("SELECT phase FROM hub_nats_user WHERE id = 1")?
        .scalar::<String>()
        .await?
    {
        None => Ok(Phase::Legacy),
        Some(value) => parse(&value).map_err(laravel::Error::msg),
    }
}

/// Stores the phase. The broker takes its users from the next render, and the Hub its own at its next start.
pub async fn set(phase: Phase) -> Result<()> {
    sql(
        "INSERT INTO hub_nats_user (id, phase, updated_at) VALUES (1, ?1, ?2)
         ON CONFLICT (id) DO UPDATE SET phase = excluded.phase, updated_at = excluded.updated_at",
    )?
    .bind(phase.as_str())
    .bind(super::ts(chrono::Utc::now()))
    .statement()
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_from_before_the_rotation_keeps_the_former_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        assert_eq!(read_stored(&path).unwrap(), Phase::Legacy);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE nodes (name TEXT)")
            .unwrap();
        assert_eq!(read_stored(&path).unwrap(), Phase::Legacy);
        conn.execute_batch(CREATE_TABLE).unwrap();
        assert_eq!(read_stored(&path).unwrap(), Phase::Legacy);
        for phase in [
            Phase::Admitted,
            Phase::Active,
            Phase::Retired,
            Phase::Legacy,
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO hub_nats_user VALUES (1, ?1, 't')",
                [phase.as_str()],
            )
            .unwrap();
            assert_eq!(read_stored(&path).unwrap(), phase);
        }
    }
}
