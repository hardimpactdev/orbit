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

#[derive(laravel::db::FromRow)]
struct CloneSource {
    incus_project: String,
    inner_volume: Option<String>,
    idmap_size: Option<i64>,
    server: String,
}

/// A caller supplies the qualified folder versions and the reserved clone row.
/// The source and runtime identity are read under the same writer reservation.
#[allow(dead_code, reason = "The Conn create alias consumes this allocation")]
pub(crate) async fn reserve_runtime(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    source: i64,
    node: i64,
    runtime_version: &str,
    agent_version: &str,
) -> laravel::Result<Result<CloneNetwork, Answer>> {
    let source_row = tx
        .query(
            "select s.incus_project,s.inner_volume,s.idmap_size,p.container_server as server
        from instances i join projects p on p.id=i.project_id
        join instances original on original.id=? and original.project_id=i.project_id
        join instance_runtimes s on s.instance_id=original.id
        where i.id=? and i.node_id=? and original.node_id=i.node_id and s.node_id=i.node_id
          and original.name='default' and i.name<>'default' and i.status='reserved'",
        )
        .bind(source)
        .bind(instance)
        .bind(node)
        .select_one_as::<CloneSource>()
        .await?;
    let Some(source_row) = source_row else {
        return Ok(Err(unavailable(
            "The default Instance is no longer available for cloning.",
        )));
    };
    let network = match reserve_network(tx, node).await? {
        Ok(network) => network,
        Err(answer) => return Ok(Err(answer)),
    };
    let name = format!("instance-{instance}");
    let inner = source_row.inner_volume.map(|_| format!("inner-{instance}"));
    let idmap = (source_row.incus_project == "orbit-instances-nested")
        .then(|| source_row.idmap_size.unwrap_or(101_000_000));
    let checkout = format!(
        "/var/lib/incus/storage-pools/orbit-instances/containers/{}_{name}/rootfs/srv/workspace",
        source_row.incus_project,
    );
    let now = crate::engine::now();
    tx.query(
        "insert into instance_runtimes (
        instance_id,node_id,incus_project,container_name,bridge_address,t3_port,
        runtime_version,agent_version,clone_source_instance_id,power_state,inner_volume,idmap_size,
        container_server,created_at,updated_at
    ) values (?,?,?,?,?,?,?,?,?,'stopped',?,?,?,?,?)",
    )
    .bind(instance)
    .bind(node)
    .bind(source_row.incus_project)
    .bind(name)
    .bind(network.address.to_string())
    .bind(network.port)
    .bind(runtime_version)
    .bind(agent_version)
    .bind(source)
    .bind(inner)
    .bind(idmap)
    .bind(source_row.server)
    .bind(&now)
    .bind(&now)
    .statement()
    .await?;
    tx.query("update instances set checkout_path=?,updated_at=? where id=?")
        .bind(checkout)
        .bind(&now)
        .bind(instance)
        .statement()
        .await?;
    Ok(Ok(network))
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
                    "create table projects (id integer primary key,container_server text)",
                    "create table instances (id integer primary key,project_id integer,node_id integer,
                        name text,status text,checkout_path text,updated_at text)",
                    "create table instance_runtimes (instance_id integer,node_id integer,bridge_address text,
                        t3_port integer,incus_project text,container_name text,runtime_version text,agent_version text,
                        clone_source_instance_id integer,power_state text,inner_volume text,idmap_size integer,
                        container_server text,created_at text,updated_at text)",
                    "insert into nodes values (2,'10.20.30.0/29',3999,null)",
                    "insert into projects values (1,'conn')",
                    "insert into instances values (4,1,2,'default','active','/default',null),
                        (5,1,2,'work','reserved','/reserved',null)",
                    "insert into instance_runtimes (instance_id,node_id,bridge_address,t3_port,incus_project,inner_volume,idmap_size)
                        values (4,2,'10.20.30.2',3800,'orbit-instances-nested','inner-4',2165536),
                        (null,3,'10.20.30.3',3801,null,null,null)",
                ] {
                    db.query(statement).statement().await?;
                }
                let mut tx = db.begin().await?;
                let network = reserve_runtime(&mut tx, 5, 4, 2, "runtime", "agent").await?.unwrap();
                assert_eq!(
                    network,
                    CloneNetwork {
                        address: Ipv4Addr::new(10, 20, 30, 3),
                        port: 3801,
                    }
                );
                let stored = tx.query("select
                    r.clone_source_instance_id,r.inner_volume,r.idmap_size,r.container_server,i.checkout_path
                    from instance_runtimes r join instances i on i.id=r.instance_id where i.id=5")
                    .select_one_as::<(i64,String,i64,String,String)>().await?;
                assert_eq!(
                    stored,
                    Some((4,"inner-5".into(),2165536,"conn".into(),
                        "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances-nested_instance-5/rootfs/srv/workspace".into()))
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
