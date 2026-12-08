//! Each development Instance's Conn Server (`conn_environments`) and the held sessions callers read for it
//! (`conn_held_sessions`).

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::{Deserialize, Serialize};

use super::{Encrypted, Result, encrypt, sql, ts};

/// A development Instance's Conn Server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Environment {
    pub instance_id: i64,
    pub node: String,
    /// The node port its proxy listens on.
    pub port: u16,
    /// Where callers reach it: the node's private address and the port.
    pub url: String,
    /// The id the server reported once it ran.
    pub environment_id: Option<String>,
}

fn environment(r: &AnyRow) -> Result<Environment> {
    Ok(Environment {
        instance_id: r.try_get(0)?,
        node: r.try_get(1)?,
        port: u16::try_from(r.try_get::<i64>(2)?)
            .map_err(|_| laravel::Error::msg("stored Conn port out of range"))?,
        url: r.try_get(3)?,
        environment_id: r.try_get(4)?,
    })
}

/// The next free port of `ports` after `last`, the one the node reserved last, wrapping at the end; `None` when every
/// port is taken (Orbit's T3 port: "the next free port after the Node's last one, wrapping").
pub fn next_port(ports: (u16, u16), used: &[u16], last: Option<u16>) -> Option<u16> {
    let (first, end) = ports;
    let span = u32::from(end) - u32::from(first) + 1;
    let start = match last {
        Some(l) if (first..=end).contains(&l) => u32::from(l) - u32::from(first) + 1,
        _ => 0,
    };
    (0..span)
        .map(|i| u16::try_from(u32::from(first) + (start + i) % span).expect("within the range"))
        .find(|p| !used.contains(p))
}

/// Reserves the Instance's server a port on `node` and records the URL at `host`. `None` when the range is full.
pub async fn reserve(
    instance_id: i64,
    node: &str,
    host: &str,
    ports: (u16, u16),
    now: DateTime<Utc>,
) -> Result<Option<Environment>> {
    let used = used_ports(node).await?;
    let Some(port) = next_port(ports, &used, used.last().copied()) else {
        return Ok(None);
    };
    let now = ts(now);
    sql(
        "INSERT INTO conn_environments (instance_id, node, port, url, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
    )?
    .bind(instance_id)
    .bind(node)
    .bind(i64::from(port))
    .bind(format!("http://{host}:{port}"))
    .bind(&now)
    .statement()
    .await?;
    get(instance_id).await
}

/// The port the next server on `node` gets, without reserving it.
pub async fn free_port(node: &str, ports: (u16, u16)) -> Result<Option<u16>> {
    let used = used_ports(node).await?;
    Ok(next_port(ports, &used, used.last().copied()))
}

/// The ports reserved on `node`, oldest first.
async fn used_ports(node: &str) -> Result<Vec<u16>> {
    sql("SELECT port FROM conn_environments WHERE node = ?1 ORDER BY created_at, instance_id")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(|r| {
            u16::try_from(r.try_get::<i64>(0)?)
                .map_err(|_| laravel::Error::msg("stored Conn port out of range"))
        })
        .collect()
}

/// Moves the Instance's server record to `port` on `node`, as a transfer moves its container. Fails when the port is
/// taken there.
pub async fn relocate(
    instance_id: i64,
    node: &str,
    host: &str,
    port: u16,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE conn_environments SET node = ?2, port = ?3, url = ?4, updated_at = ?5 WHERE instance_id = ?1")?
        .bind(instance_id)
        .bind(node)
        .bind(i64::from(port))
        .bind(format!("http://{host}:{port}"))
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn get(instance_id: i64) -> Result<Option<Environment>> {
    sql("SELECT instance_id, node, port, url, environment_id FROM conn_environments WHERE instance_id = ?1")?
        .bind(instance_id)
        .select_one()
        .await?
        .as_ref()
        .map(environment)
        .transpose()
}

/// The server whose environment id is `id`.
pub async fn by_environment(id: &str) -> Result<Option<Environment>> {
    sql("SELECT instance_id, node, port, url, environment_id FROM conn_environments WHERE environment_id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(environment)
        .transpose()
}

/// Records the environment id the server reported.
pub async fn set_environment_id(instance_id: i64, id: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_environments SET environment_id = ?2, updated_at = ?3 WHERE instance_id = ?1",
    )?
    .bind(instance_id)
    .bind(id)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

// ---- held sessions ----

/// The states of a held session.
pub mod status {
    pub const ISSUING: &str = "issuing";
    pub const HELD: &str = "held";
    pub const REVOKING: &str = "revoking";
}

/// One session a consumer node holds on an Instance's server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub id: i64,
    pub instance_id: i64,
    pub consumer: String,
    pub subject: String,
    pub status: String,
    /// The server's id of the session, once issued.
    pub session_id: Option<String>,
    /// The bearer token, once issued. A secret: shown only to its consumer, never logged.
    pub token: Option<String>,
}

fn held(r: &AnyRow) -> Result<Held> {
    Ok(Held {
        id: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        consumer: r.try_get(2)?,
        subject: r.try_get(3)?,
        status: r.try_get(4)?,
        session_id: r.try_get(5)?,
        token: r
            .try_get::<Option<Encrypted<String>>>(6)?
            .map(Encrypted::into_inner),
    })
}

/// The consumer's open session on the Instance: `issuing` or `held`.
pub async fn open(instance_id: i64, consumer: &str) -> Result<Option<Held>> {
    sql("SELECT id, instance_id, consumer, subject, status, session_id, token FROM conn_held_sessions
         WHERE instance_id = ?1 AND consumer = ?2 AND status IN ('issuing', 'held')")?
    .bind(instance_id)
    .bind(consumer)
    .select_one()
    .await?
    .as_ref()
    .map(held)
    .transpose()
}

pub async fn get_held(id: i64) -> Result<Option<Held>> {
    sql("SELECT id, instance_id, consumer, subject, status, session_id, token FROM conn_held_sessions WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(held)
        .transpose()
}

/// Records a session the Gateway is about to issue under `subject`.
pub async fn insert_issuing(
    instance_id: i64,
    consumer: &str,
    subject: &str,
    now: DateTime<Utc>,
) -> Result<i64> {
    let now = ts(now);
    sql("INSERT INTO conn_held_sessions (instance_id, consumer, subject, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id")?
    .bind(instance_id)
    .bind(consumer)
    .bind(subject)
    .bind(status::ISSUING)
    .bind(&now)
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))
}

/// Records the issued session on an `issuing` row. False when the row is no longer issuing: the consumer's access ended
/// meanwhile, so the row only learns the session's id, to revoke it.
pub async fn set_held(id: i64, session_id: &str, token: &str, now: DateTime<Utc>) -> Result<bool> {
    let changed = sql(
        "UPDATE conn_held_sessions SET status = ?2, session_id = ?3, token = ?4, updated_at = ?5
         WHERE id = ?1 AND status = ?6",
    )?
    .bind(id)
    .bind(status::HELD)
    .bind(session_id)
    .bind(&encrypt(token.to_owned()).await?)
    .bind(ts(now))
    .bind(status::ISSUING)
    .update()
    .await?;
    if changed == 0 {
        sql("UPDATE conn_held_sessions SET session_id = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(session_id)
            .bind(ts(now))
            .update()
            .await?;
    }
    Ok(changed > 0)
}

pub async fn delete_held(ids: &[i64]) -> Result<()> {
    for id in ids {
        sql("DELETE FROM conn_held_sessions WHERE id = ?1")?
            .bind(*id)
            .delete()
            .await?;
    }
    Ok(())
}

/// One open session turns `revoking` and loses its token: its hold failed, so whatever the server issued goes.
pub async fn mark_held_revoking(id: i64, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_held_sessions SET status = ?2, token = NULL, updated_at = ?3
         WHERE id = ?1 AND status IN ('issuing', 'held')",
    )?
    .bind(id)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// The running `conn.session_hold` Operation of row `held`.
pub async fn hold_operation(held: i64) -> Result<Option<String>> {
    sql(
        "SELECT id FROM operations WHERE status = 'running' AND kind = 'conn.session_hold'
         AND json_extract(params, '$.held_id') = ?1",
    )?
    .bind(held)
    .scalar()
    .await
}

/// Every open session of `consumer` on Instances of `serving` turns `revoking` and loses its token, so the Gateway never
/// hands it out again.
pub async fn mark_revoking(consumer: &str, serving: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE conn_held_sessions SET status = ?3, token = NULL, updated_at = ?4
         WHERE consumer = ?1 AND status IN ('issuing', 'held')
           AND instance_id IN (SELECT id FROM instances WHERE node = ?2)",
    )?
    .bind(consumer)
    .bind(serving)
    .bind(status::REVOKING)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// One tracked Conn Server session, with only the fields needed to revoke it.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Revocation {
    pub id: i64,
    pub subject: String,
}

/// Open sessions to check against the receiving node's grants before a transfer publishes the server.
pub(crate) async fn open_consumers(instance_id: i64) -> Result<Vec<(i64, String)>> {
    sql("SELECT id, consumer FROM conn_held_sessions
         WHERE instance_id = ?1 AND status IN ('issuing', 'held') ORDER BY id")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// The subjects a transferred Conn Server carries that must be revoked before it is published.
pub(crate) async fn transfer_revocations(instance_id: i64) -> Result<Vec<Revocation>> {
    sql("SELECT id, subject FROM conn_held_sessions
         WHERE instance_id = ?1 AND status = 'revoking' ORDER BY id")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Revocation {
            id: r.try_get(0)?,
            subject: r.try_get(1)?,
        })
    })
    .collect()
}

/// Every Conn access edge using a node as either consumer or serving host.
pub(crate) async fn identity_session_edges(node: &str) -> Result<Vec<(String, String)>> {
    sql("SELECT DISTINCT s.consumer, i.node FROM conn_held_sessions s JOIN instances i ON i.id = s.instance_id
         WHERE s.consumer = ?1 OR i.node = ?1 ORDER BY 1, 2")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// The Instances of `serving` on whose server `consumer` still has sessions to revoke.
pub async fn revoking_instances(consumer: &str, serving: &str) -> Result<Vec<i64>> {
    sql("SELECT DISTINCT s.instance_id FROM conn_held_sessions s JOIN instances i ON i.id = s.instance_id
         WHERE s.consumer = ?1 AND i.node = ?2 AND s.status = 'revoking' ORDER BY s.instance_id")?
    .bind(consumer)
    .bind(serving)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// The sessions of `consumer` to revoke on the Instance's server.
pub async fn revoking(instance_id: i64, consumer: &str) -> Result<Vec<Held>> {
    sql("SELECT id, instance_id, consumer, subject, status, session_id, token FROM conn_held_sessions
         WHERE instance_id = ?1 AND consumer = ?2 AND status = 'revoking' ORDER BY id")?
    .bind(instance_id)
    .bind(consumer)
    .select()
    .await?
    .iter()
    .map(held)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, instances as idb};

    #[laravel::test(app = crate::app::testing)]
    async fn a_moved_server_takes_its_new_port_and_frees_the_old_one() {
        db::insert_node("a", "10.9.0.5", &[], Utc::now())
            .await
            .unwrap();
        db::insert_node("b", "10.9.0.6", &[], Utc::now())
            .await
            .unwrap();
        let id = crate::api::instances::tests::instance_on(
            "a",
            "shop",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        let ports = (4800, 4801);
        reserve(id, "a", "10.9.0.5", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(free_port("a", ports).await.unwrap(), Some(4801));
        assert_eq!(free_port("b", ports).await.unwrap(), Some(4800));
        relocate(id, "b", "10.9.0.6", 4800, Utc::now())
            .await
            .unwrap();
        let moved = get(id).await.unwrap().unwrap();
        assert_eq!(
            (moved.node.as_str(), moved.port, moved.url.as_str()),
            ("b", 4800, "http://10.9.0.6:4800")
        );
        assert_eq!(free_port("a", ports).await.unwrap(), Some(4800));
        // A port another server holds on the node is refused.
        let other = crate::api::instances::tests::instance_on(
            "a",
            "blog",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        reserve(other, "a", "10.9.0.5", ports, Utc::now())
            .await
            .unwrap()
            .unwrap();
        assert!(
            relocate(id, "a", "10.9.0.5", 4800, Utc::now())
                .await
                .is_err()
        );
    }

    #[test]
    fn the_next_port_follows_the_last_and_wraps() {
        assert_eq!(next_port((3800, 3802), &[], None), Some(3800));
        assert_eq!(next_port((3800, 3802), &[3800], Some(3800)), Some(3801));
        // After the last one, wrapping, skipping the ones in use.
        assert_eq!(
            next_port((3800, 3802), &[3800, 3802], Some(3802)),
            Some(3801)
        );
        // A freed lower port is not reused before the range wraps.
        assert_eq!(next_port((3800, 3802), &[3801], Some(3801)), Some(3802));
        assert_eq!(
            next_port((3800, 3802), &[3800, 3801, 3802], Some(3801)),
            None
        );
        assert_eq!(next_port((4800, 4800), &[], Some(3900)), Some(4800));
    }
}
