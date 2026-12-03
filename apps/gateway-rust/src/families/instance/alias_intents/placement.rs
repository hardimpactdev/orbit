use std::{collections::BTreeSet, net::Ipv4Addr};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

const T3_PORT_FIRST: i64 = 3800;
const T3_PORT_LAST: i64 = 3999;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CloneNetwork {
    pub(crate) address: Ipv4Addr,
    pub(crate) port: i64,
}

#[derive(laravel::db::FromRow)]
struct NodeNetwork {
    instance_bridge: Option<String>,
    t3_port_last: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Occupied {
    bridge_address: String,
    t3_port: Option<i64>,
}

/// Allocate under the Instance runtime writer reservation. The caller inserts the runtime
/// in this transaction, which also owns the update of the Node's port cursor.
#[allow(
    dead_code,
    reason = "The Conn clone admission consumes this allocation"
)]
pub(crate) async fn reserve_network(
    tx: &mut AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Result<CloneNetwork, Answer>> {
    let Some(settings) = tx
        .query("select instance_bridge,t3_port_last from nodes where id=?")
        .bind(node)
        .select_one_as::<NodeNetwork>()
        .await?
    else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )));
    };
    let Some(bridge) = settings.instance_bridge else {
        return Ok(Err(unavailable(
            "The Node has no Instance bridge yet: converge its app-dev role first.",
        )));
    };
    let (network, broadcast) = bridge_range(&bridge)
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let occupied = tx
        .query("select bridge_address,t3_port from instance_runtimes where node_id=?")
        .bind(node)
        .select_as::<Occupied>()
        .await?;
    let addresses: BTreeSet<_> = occupied
        .iter()
        .filter_map(|row| row.bridge_address.parse::<Ipv4Addr>().ok())
        .collect();
    let Some(address) = (network + 2..broadcast - 1)
        .map(Ipv4Addr::from)
        .find(|address| !addresses.contains(address))
    else {
        return Ok(Err(unavailable(
            "The Node's Instance bridge has no free address.",
        )));
    };
    let ports: BTreeSet<_> = occupied.iter().filter_map(|row| row.t3_port).collect();
    let after = settings
        .t3_port_last
        .filter(|last| (T3_PORT_FIRST..T3_PORT_LAST).contains(last))
        .map_or(T3_PORT_FIRST, |last| last + 1);
    let Some(port) = (after..=T3_PORT_LAST)
        .chain(T3_PORT_FIRST..after)
        .find(|port| !ports.contains(port))
    else {
        return Ok(Err(unavailable("The Node has no free T3 port.")));
    };
    tx.query("update nodes set t3_port_last=?,updated_at=? where id=?")
        .bind(port)
        .bind(crate::engine::now())
        .bind(node)
        .statement()
        .await?;
    Ok(Ok(CloneNetwork { address, port }))
}

fn bridge_range(cidr: &str) -> Option<(u32, u32)> {
    let (address, prefix) = cidr.split_once('/')?;
    let network = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let prefix = prefix.parse::<u32>().ok()?;
    if !(8..=30).contains(&prefix) {
        return None;
    }
    let host_mask = u32::MAX >> prefix;
    (network & host_mask == 0).then_some((network, network | host_mask))
}

fn unavailable(message: &'static str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "instance.host_unavailable",
        message,
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clone_network_wraps_and_skips_a_port_in_use() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let db = crate::activity_http::gateway_db()?;
                for statement in [
                    "create table nodes (id integer primary key,instance_bridge text,t3_port_last integer,updated_at text)",
                    "create table instance_runtimes (node_id integer,bridge_address text,t3_port integer)",
                    "insert into nodes values (2,'10.20.30.0/29',3999,null)",
                    "insert into instance_runtimes values (2,'10.20.30.2',3800),(3,'10.20.30.3',3801)",
                ] {
                    db.query(statement).statement().await?;
                }
                let mut tx = db.begin().await?;
                let network = reserve_network(&mut tx, 2).await?.unwrap();
                assert_eq!(
                    network,
                    CloneNetwork {
                        address: Ipv4Addr::new(10, 20, 30, 3),
                        port: 3801,
                    }
                );
                tx.rollback().await?;
                assert_eq!(
                    db.query("select t3_port_last from nodes where id=2")
                        .scalar::<i64>()
                        .await?,
                    Some(3999)
                );
                Ok(())
            })
            .await
    }
}
