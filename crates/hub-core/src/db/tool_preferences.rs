//! Fleet preferences and full node overrides. A missing row inherits, so fleet edits
//! immediately apply to every node without an override.

use super::{Result, json, sql};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Preferences {
    pub priority: Vec<String>,
    pub muted: Vec<String>,
}

pub fn defaults(platform: &str) -> Option<&'static [&'static str]> {
    match platform {
        "macos" => Some(&[
            "orbit",
            "brew-cask",
            "brew",
            "vp",
            "bun",
            "uv",
            "cargo",
            "mas",
            "npm",
            "pnpm",
            "composer",
        ]),
        "linux" => Some(&["orbit", "apt", "release"]),
        _ => None,
    }
}

#[derive(Debug, Serialize)]
pub struct Effective {
    pub platform: String,
    pub node: Option<String>,
    pub source: &'static str,
    #[serde(flatten)]
    pub preferences: Preferences,
}

pub async fn get(platform: &str, node: Option<&str>) -> Result<Effective> {
    let row = sql("SELECT node IS NOT NULL, preferences FROM tool_preferences
                  WHERE platform = ?1 AND (node = (SELECT id FROM nodes WHERE name = ?2) OR node IS NULL)
                  ORDER BY node IS NOT NULL DESC LIMIT 1")?
    .bind(platform)
    .bind(node)
    .select_one()
    .await?;
    let (source, preferences) = if let Some(row) = row {
        (
            if row.try_get::<i64>(0)? == 1 {
                "node"
            } else {
                "fleet"
            },
            json(&row, 1)?,
        )
    } else {
        let priority = defaults(platform)
            .ok_or_else(|| laravel::Error::msg("unsupported tool platform"))?
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        (
            "default",
            Preferences {
                priority,
                muted: Vec::new(),
            },
        )
    };
    Ok(Effective {
        platform: platform.into(),
        node: node.map(str::to_owned),
        source,
        preferences,
    })
}

pub async fn put(platform: &str, node: Option<&str>, preferences: &Preferences) -> Result<()> {
    let value = serde_json::to_string(preferences)
        .map_err(|_| laravel::Error::msg("could not encode tool preferences"))?;
    sql(
        "INSERT INTO tool_preferences (platform, node, preferences) VALUES (?1, COALESCE((SELECT id FROM nodes WHERE name = ?2), ?2), ?3)
         ON CONFLICT DO UPDATE SET preferences = excluded.preferences",
    )?
    .bind(platform)
    .bind(node)
    .bind(value)
    .statement()
    .await?;
    Ok(())
}

pub async fn reset(platform: &str, node: Option<&str>) -> Result<()> {
    sql("DELETE FROM tool_preferences WHERE platform = ?1 AND CASE WHEN ?2 IS NULL THEN node IS NULL ELSE node = (SELECT id FROM nodes WHERE name = ?2) END")?
        .bind(platform)
        .bind(node)
        .statement()
        .await?;
    Ok(())
}
