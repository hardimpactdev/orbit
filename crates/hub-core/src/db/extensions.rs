//! The extension switches: a row in `extension_switches` means the extension is on.

use chrono::Utc;
use orbit_extension::Switches;

use super::{Result, sql, ts};

/// The slugs of the extensions that are on.
pub async fn enabled() -> Result<Vec<String>> {
    sql("SELECT slug FROM extension_switches ORDER BY slug")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get::<String>(0))
        .collect()
}

/// Whether the extension with this slug is on.
pub async fn is_enabled(slug: &str) -> Result<bool> {
    Ok(sql("SELECT 1 FROM extension_switches WHERE slug = ?1")?
        .bind(slug)
        .scalar::<i64>()
        .await?
        .is_some())
}

/// Turns the extension on or off. Turning it on again keeps its first `enabled_at`.
pub async fn set(slug: &str, enabled: bool) -> Result<()> {
    if enabled {
        sql("INSERT INTO extension_switches (slug, enabled_at) VALUES (?1, ?2) ON CONFLICT (slug) DO NOTHING")?
            .bind(slug)
            .bind(ts(Utc::now()))
            .statement()
            .await?;
    } else {
        sql("DELETE FROM extension_switches WHERE slug = ?1")?
            .bind(slug)
            .statement()
            .await?;
    }
    Ok(())
}

/// The switches on the Gateway's database, for the registry's rules.
pub struct Store;

impl Switches for Store {
    type Error = laravel::Error;

    async fn is_enabled(&self, slug: &str) -> Result<bool> {
        is_enabled(slug).await
    }

    async fn turn_on(&self, slug: &str) -> Result<()> {
        set(slug, true).await
    }

    async fn turn_off(&self, slug: &str) -> Result<()> {
        set(slug, false).await
    }
}
