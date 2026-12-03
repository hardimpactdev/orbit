//! Shared Route publication checks for Gateway admissions.
use laravel::db::AnyTransaction;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::route_engine::{invalid, text};

/// Check both kinds of publication hold in the caller's admission transaction.
pub(crate) async fn held(tx: &mut AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    Ok(tx
        .query(
            "select operation_id from route_publication_holds where node_id = ? union all
             select operation_id from route_withdrawal_holds where node_id = ? limit 1",
        )
        .bind(node)
        .bind(node)
        .scalar::<i64>()
        .await?
        .is_some())
}

/// Reserve the Node for the admitted Operation in the same writer transaction.
pub(crate) async fn acquire(
    tx: &mut AnyTransaction<'_>,
    operation: i64,
    node: i64,
    at: &str,
) -> laravel::Result<()> {
    tx.query(
        "insert into route_publication_holds (node_id,operation_id,created_at) values (?, ?, ?)",
    )
    .bind(node)
    .bind(operation)
    .bind(at)
    .statement()
    .await?;
    Ok(())
}

/// Verify the rendered configuration against its version and listener metadata.
pub(crate) fn validate_caddy_snapshot(caddy: &Value) -> laravel::Result<(&str, String)> {
    let content = text(caddy, "content")?;
    let hash = hex::encode(Sha256::digest(content.as_bytes()));
    let addresses = caddy["listen_addresses"].as_array();
    if !content.starts_with("# Managed by Orbit: Node Caddy build\n")
        || caddy["version"] != hash[..32]
        || caddy["unserved"].as_bool().is_none()
        || addresses.is_none_or(|rows| {
            rows.iter().any(|row| {
                row.as_str()
                    .is_none_or(|ip| ip.parse::<std::net::Ipv4Addr>().is_err())
            })
        })
    {
        return Err(invalid("caddy.input_invalid"));
    }
    Ok((content, hash))
}
