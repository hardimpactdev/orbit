//! What `node:update` writes: a node's name, platform and WireGuard public key.

use laravel::db::sqlx::AssertSqlSafe;

use super::{Result, sql};

/// The node that holds this WireGuard public key, if any.
pub async fn node_by_wireguard_key(key: &str) -> Result<Option<String>> {
    sql("SELECT name FROM nodes WHERE wireguard_public_key = ?1")?
        .bind(key)
        .scalar::<String>()
        .await
}

pub async fn set_platform(node: &str, platform: &str) -> Result<()> {
    sql("UPDATE nodes SET platform = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(platform)
        .statement()
        .await?;
    Ok(())
}

pub async fn set_wireguard_key(node: &str, key: &str) -> Result<()> {
    sql("UPDATE nodes SET wireguard_public_key = ?2 WHERE name = ?1")?
        .bind(node)
        .bind(key)
        .statement()
        .await?;
    Ok(())
}

pub async fn set_settings(node: &str, settings: &orbit_proto::RoleSettings) -> Result<()> {
    let raw = serde_json::to_string(settings)
        .map_err(|e| laravel::Error::msg(format!("serialize node settings: {e}")))?;
    sql("UPDATE nodes SET settings = ?2, settings_backfilled = 1 WHERE name = ?1")?
        .bind(node)
        .bind(&raw)
        .statement()
        .await?;
    Ok(())
}

/// Extracts non-default [`orbit_proto::RoleSettings`] fields from a stored `node.add` Operation's
/// `params` JSON (checking `params.settings` first, then top-level `http_port`/`https_port` and
/// owned field names). Fields equal to Orbit's defaults are left out (`None`).
pub fn role_settings_from_node_add(input: &serde_json::Value) -> orbit_proto::RoleSettings {
    use orbit_proto::role_settings::{
        DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT, DEFAULT_MAILPIT_SMTP_PORT,
        DEFAULT_MAILPIT_UI_PORT, MIN_ZFS_ARC_MAX_BYTES, is_incus_name, is_zfs_dataset,
    };

    let settings = input.get("settings").and_then(serde_json::Value::as_object);
    let top = input.as_object();
    let get = |keys: &[&str]| -> Option<&serde_json::Value> {
        for key in keys {
            if let Some(v) = settings.and_then(|m| m.get(*key)).filter(|v| !v.is_null()) {
                return Some(v);
            }
        }
        for key in keys {
            if let Some(v) = top.and_then(|m| m.get(*key)).filter(|v| !v.is_null()) {
                return Some(v);
            }
        }
        None
    };
    let port = |keys: &[&str], default: u16| -> Option<u16> {
        get(keys)?
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|&p| p > 0 && p != default)
    };
    let non_empty_str = |keys: &[&str]| -> Option<String> {
        get(keys)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    orbit_proto::RoleSettings {
        caddy_http_port: port(&["caddy_http_port", "http_port"], DEFAULT_CADDY_HTTP_PORT),
        caddy_https_port: port(
            &["caddy_https_port", "https_port"],
            DEFAULT_CADDY_HTTPS_PORT,
        ),
        instance_project: non_empty_str(&["instance_project"])
            .filter(|p| is_incus_name(p) && p != "default"),
        instance_pool: non_empty_str(&["instance_pool"]).filter(|p| is_incus_name(p)),
        zfs_parent_dataset: non_empty_str(&["zfs_parent_dataset"]).filter(|d| is_zfs_dataset(d)),
        zfs_arc_max: get(&["zfs_arc_max"])
            .and_then(serde_json::Value::as_u64)
            .filter(|&c| c >= MIN_ZFS_ARC_MAX_BYTES),
        mailpit_smtp_port: port(&["mailpit_smtp_port"], DEFAULT_MAILPIT_SMTP_PORT),
        mailpit_ui_port: port(&["mailpit_ui_port"], DEFAULT_MAILPIT_UI_PORT),
    }
}

/// Fills missing (`None`) [`orbit_proto::RoleSettings`] fields on nodes whose settings have not
/// yet been backfilled (`settings_backfilled = 0`) from their newest `node.add` Operation input,
/// leaving out fields equal to Orbit's defaults, and marks each processed node
/// `settings_backfilled = 1`. Returns how many nodes had their stored `settings` updated.
pub async fn backfill_role_settings_tx(tx: &mut laravel::db::AnyTransaction<'_>) -> Result<usize> {
    let nodes = tx
        .query("SELECT name, settings FROM nodes WHERE settings_backfilled = 0 ORDER BY name")
        .select()
        .await?;
    let mut updated = 0;
    for row in nodes {
        let name: String = row.try_get(0)?;
        let raw_settings: String = row.try_get(1)?;
        let current: orbit_proto::RoleSettings =
            serde_json::from_str(&raw_settings).unwrap_or_default();
        let params: Option<String> = tx
            .query(
                "SELECT params FROM operations WHERE node = ?1 AND kind = 'node.add' ORDER BY created_at DESC LIMIT 1",
            )
            .bind(&name)
            .scalar()
            .await?;
        let mut next = current.clone();
        if let Some(params) = params
            && let Ok(input) = serde_json::from_str::<serde_json::Value>(&params)
        {
            let from_add = role_settings_from_node_add(&input);
            if next.caddy_http_port.is_none() {
                next.caddy_http_port = from_add.caddy_http_port;
            }
            if next.caddy_https_port.is_none() {
                next.caddy_https_port = from_add.caddy_https_port;
            }
            if next.instance_project.is_none() {
                next.instance_project = from_add.instance_project;
            }
            if next.instance_pool.is_none() {
                next.instance_pool = from_add.instance_pool;
            }
            if next.zfs_parent_dataset.is_none() {
                next.zfs_parent_dataset = from_add.zfs_parent_dataset;
            }
            if next.zfs_arc_max.is_none() {
                next.zfs_arc_max = from_add.zfs_arc_max;
            }
            if next.mailpit_smtp_port.is_none() {
                next.mailpit_smtp_port = from_add.mailpit_smtp_port;
            }
            if next.mailpit_ui_port.is_none() {
                next.mailpit_ui_port = from_add.mailpit_ui_port;
            }
        }
        if next != current {
            match next.validate() {
                Ok(()) => {
                    let encoded = serde_json::to_string(&next).map_err(|e| {
                        laravel::Error::msg(format!("serialize backfilled node settings: {e}"))
                    })?;
                    tx.query(
                        "UPDATE nodes SET settings = ?2, settings_backfilled = 1 WHERE name = ?1",
                    )
                    .bind(&name)
                    .bind(&encoded)
                    .statement()
                    .await?;
                    updated += 1;
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        node = %name,
                        %err,
                        "skipping invalid backfilled role settings from node.add"
                    );
                }
            }
        }
        tx.query("UPDATE nodes SET settings_backfilled = 1 WHERE name = ?1")
            .bind(&name)
            .statement()
            .await?;
    }
    Ok(updated)
}

/// Runs [`backfill_role_settings_tx`] inside a transaction (called at Gateway startup for any
/// nodes missed by the migration).
pub async fn backfill_role_settings() -> Result<usize> {
    laravel::db::transaction(async |tx| backfill_role_settings_tx(tx).await).await
}

/// Whether any Operation on the node is still running.
pub async fn has_running_operation(node: &str) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM operations WHERE node = ?1 AND status = 'running' LIMIT 1")?
            .bind(node)
            .scalar::<i64>()
            .await?
            .is_some(),
    )
}

/// Renames a node in the caller's transaction: the node itself, every column whose foreign key names `nodes`, and the
/// node of its Operations. The foreign keys are checked when the transaction commits, so the order of the updates does
/// not matter. The columns come from the schema, so a table added later follows without a change here.
pub async fn rename(old: &str, new: &str) -> Result<()> {
    sql("PRAGMA defer_foreign_keys = ON")?.statement().await?;
    let references = sql(
        "SELECT m.name, p.\"from\" FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) p
         WHERE m.type = 'table' AND p.\"table\" = 'nodes' ORDER BY m.name",
    )?
    .select()
    .await?;
    sql("UPDATE nodes SET name = ?2 WHERE name = ?1")?
        .bind(old)
        .bind(new)
        .statement()
        .await?;
    for r in &references {
        let (table, column): (String, String) = (r.try_get(0)?, r.try_get(1)?);
        // Both names come from the schema; quoting keeps them identifiers.
        let statement = format!(
            "UPDATE \"{}\" SET \"{}\" = ?2 WHERE \"{}\" = ?1",
            table.replace('"', "\"\""),
            column.replace('"', "\"\""),
            column.replace('"', "\"\"")
        );
        laravel::db::default_connection()?
            .query(AssertSqlSafe(statement))
            .bind(old)
            .bind(new)
            .statement()
            .await?;
    }
    sql("UPDATE operations SET node = ?2 WHERE node = ?1")?
        .bind(old)
        .bind(new)
        .statement()
        .await?;
    Ok(())
}

/// The nodes that hold `role`, with its status on each, by node name.
pub async fn role_holders(role: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT node, status FROM node_roles WHERE role = ?1 ORDER BY node")?
        .bind(role)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}
