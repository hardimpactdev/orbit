//! Task-owned clone runtime reservation inside the Instance admission transaction.

use std::{collections::BTreeSet, net::Ipv4Addr};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

const FIRST: i64 = 3800;
const LAST: i64 = 3999;

#[derive(Debug, Eq, PartialEq, laravel::db::FromRow)]
pub struct CopyRuntime {
    pub incus_project: String,
    pub container_name: String,
    pub bridge_address: String,
    pub t3_port: i64,
    pub inner_volume: Option<String>,
    pub idmap_size: Option<i64>,
}

pub struct ReservedCopy {
    pub instance: i64,
    pub checkout: String,
    pub prepare: String,
    pub runtime: CopyRuntime,
}

/// Reserve the named Instance and runtime together, after placement has been
/// qualified. The outer transaction must also bind the create Operation.
pub async fn reserve_owned(
    tx: &mut AnyTransaction<'_>,
    owner: super::instance_admission::CopyOwner,
    node: i64,
    clone_source: i64,
    runtime_version: &str,
    agent_version: &str,
) -> laravel::Result<Result<ReservedCopy, Answer>> {
    tx.query("update instances set id=id where 0")
        .statement()
        .await?;
    let name = format!("task-{}", owner.task);
    if tx.query(
        "select id from instances where (project_id=? and name=?) or task_workspace_owner_id=? limit 1",
    ).bind(owner.project).bind(&name).bind(owner.task).scalar::<i64>().await?.is_some() {
        return Ok(Err(error(StatusCode::CONFLICT, "tasks.copy_name_taken",
            &format!("A task copy is a new clone of the default; Instance [{name}] cannot be one."), json!([]))));
    }

    let mut reservation = tx.begin().await?;
    let prepare = uuid::Uuid::new_v4().to_string();
    let hold = format!(
        "/var/lib/orbit/instance-reservations/{}",
        uuid::Uuid::new_v4()
    );
    let now = crate::engine::now();
    let instance = reservation.query(
        "insert into instances(project_id,node_id,name,source_layout,checkout_path,source_prepare_id,
            branch_override,status,first_setup_pending,task_workspace_owner_id,created_at,updated_at)
         values (?,?,?,'checkout',?,?,?,'reserved',1,?,?,?) returning id",
    ).bind(owner.project).bind(node).bind(&name).bind(hold).bind(&prepare).bind(&name)
        .bind(owner.task).bind(&now).bind(&now).insert_returning_id().await?
        .ok_or_else(|| crate::engine::fail("tasks.copy_reservation_missing"))?;
    let runtime = match reserve(
        &mut reservation,
        instance,
        clone_source,
        runtime_version,
        agent_version,
    )
    .await?
    {
        Ok(runtime) => runtime,
        Err(answer) => {
            reservation.rollback().await?;
            return Ok(Err(answer));
        }
    };
    let checkout = format!(
        "/var/lib/incus/storage-pools/orbit-instances/containers/{}_{}/rootfs/srv/workspace",
        runtime.incus_project, runtime.container_name
    );
    reservation
        .query("update instances set checkout_path=?,updated_at=? where id=?")
        .bind(&checkout)
        .bind(&now)
        .bind(instance)
        .statement()
        .await?;
    reservation.commit().await?;
    Ok(Ok(ReservedCopy {
        instance,
        checkout,
        prepare,
        runtime,
    }))
}

#[derive(laravel::db::FromRow)]
struct Placement {
    node: i64,
    bridge: Option<String>,
    last_port: Option<i64>,
    incus_project: String,
    inner_volume: Option<String>,
    idmap_size: Option<i64>,
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "instance.host_unavailable",
        message,
        json!([]),
    )
}

fn bridge_address(bridge: &str, taken: &BTreeSet<u32>) -> Option<Ipv4Addr> {
    let (address, prefix) = bridge.split_once('/')?;
    let address = u32::from(address.parse::<Ipv4Addr>().ok()?);
    let prefix = prefix.parse::<u32>().ok().filter(|prefix| *prefix <= 32)?;
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    let network = address & mask;
    let broadcast = network | !mask;
    // The bridge uses the first host address and the image build uses the last.
    let first = network.checked_add(2)?;
    let end = broadcast.checked_sub(1)?;
    (first..end)
        .find(|address| !taken.contains(address))
        .map(Ipv4Addr::from)
}

fn t3_port(last: Option<i64>, taken: &BTreeSet<i64>) -> Option<i64> {
    let next = last
        .filter(|port| (FIRST..LAST).contains(port))
        .map_or(FIRST, |port| port + 1);
    (next..=LAST)
        .chain(FIRST..next)
        .find(|port| !taken.contains(port))
}

/// Reserve the copy's bridge address, T3 port and Conn runtime. The caller has
/// already qualified the seed and folder artifacts and inserted the Instance.
/// The Node admission lock and writer cover both this reservation and the Operation.
pub async fn reserve(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    clone_source: i64,
    runtime_version: &str,
    agent_version: &str,
) -> laravel::Result<Result<CopyRuntime, Answer>> {
    tx.query("update instance_runtimes set id=id where 0")
        .statement()
        .await?;
    let Some(placement) = tx
        .query(
            "select i.node_id as node,n.instance_bridge as bridge,n.t3_port_last as last_port,
                    r.incus_project,r.inner_volume,r.idmap_size
             from instances i join nodes n on n.id=i.node_id
             join instances d on d.project_id=i.project_id and d.name='default'
             join instance_runtimes r on r.instance_id=d.id and r.node_id=d.node_id
             where i.id=? and d.id=? and i.task_workspace_owner_id is not null
                and i.id!=d.id and r.incus_project in ('orbit-instances','orbit-instances-nested')",
        )
        .bind(instance)
        .bind(clone_source)
        .select_one_as::<Placement>()
        .await?
    else {
        return Ok(Err(unavailable("The task copy has no eligible placement.")));
    };
    if let Some(recorded) = tx
        .query("select incus_project,container_name,bridge_address,t3_port,inner_volume,idmap_size
               from instance_runtimes where instance_id=? and clone_source_instance_id=? and node_id=?")
        .bind(instance)
        .bind(clone_source)
        .bind(placement.node)
        .select_one_as::<CopyRuntime>()
        .await?
    {
        return Ok(Ok(recorded));
    }
    let Some(bridge) = placement.bridge.as_deref() else {
        return Ok(Err(unavailable(
            "The Node has no Instance bridge yet: converge its app-dev role first.",
        )));
    };
    let occupied = tx
        .query("select bridge_address,t3_port from instance_runtimes where node_id=?")
        .bind(placement.node)
        .select_as::<(String, Option<i64>)>()
        .await?;
    let addresses = occupied
        .iter()
        .filter_map(|(address, _)| address.parse::<Ipv4Addr>().ok().map(u32::from))
        .collect();
    let ports = occupied.iter().filter_map(|(_, port)| *port).collect();
    let Some(address) = bridge_address(bridge, &addresses) else {
        return Ok(Err(unavailable(
            "The Node's Instance bridge has no free address.",
        )));
    };
    let Some(port) = t3_port(placement.last_port, &ports) else {
        return Ok(Err(unavailable("The Node has no free T3 port.")));
    };

    let name = format!("instance-{instance}");
    let inner = placement.inner_volume.map(|_| format!("inner-{instance}"));
    let idmap = (placement.incus_project == "orbit-instances-nested")
        .then(|| placement.idmap_size.unwrap_or(101_000_000));
    let now = crate::engine::now();
    let reserved = tx.query(
        "insert into instance_runtimes (instance_id,node_id,incus_project,container_name,bridge_address,t3_port,
            container_server,runtime_version,agent_version,clone_source_instance_id,power_state,inner_volume,
            idmap_size,created_at,updated_at)
         values (?,?,?,?,?,?,'conn',?,?,?,'stopped',?,?,?,?)
         returning incus_project,container_name,bridge_address,t3_port,inner_volume,idmap_size",
    ).bind(instance).bind(placement.node).bind(placement.incus_project).bind(name)
      .bind(address.to_string()).bind(port).bind(runtime_version).bind(agent_version)
      .bind(clone_source).bind(inner).bind(idmap).bind(&now).bind(&now)
      .select_one_as::<CopyRuntime>().await?
      .ok_or_else(|| crate::engine::fail("tasks.copy_runtime_missing"))?;
    tx.query("update nodes set t3_port_last=? where id=?")
        .bind(port)
        .bind(placement.node)
        .statement()
        .await?;
    Ok(Ok(reserved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_allocation_reserves_the_bridge_and_build_slots() {
        let used = [u32::from(Ipv4Addr::new(10, 4, 0, 2))].into();
        assert_eq!(
            bridge_address("10.4.0.0/29", &used),
            Some(Ipv4Addr::new(10, 4, 0, 3))
        );
        assert_eq!(bridge_address("10.4.0.0/30", &used), None);
    }

    #[test]
    fn port_wraps_and_skips_used_ports() {
        assert_eq!(t3_port(Some(3998), &[3999, 3800].into()), Some(3801));
        assert_eq!(t3_port(Some(3999), &BTreeSet::new()), Some(3800));
        assert_eq!(t3_port(None, &(3800..=3999).collect()), None);
    }
    #[tokio::test]
    async fn runtime_and_port_cursor_share_the_outer_transaction() {
        use laravel::config::database::{ConnectionConfig, Database};
        use laravel::db::DatabaseManager;
        use laravel::db::sqlx::sqlite::SqliteConnectOptions;

        let dir = tempfile::tempdir().unwrap();
        let db = DatabaseManager::new(&Database::default(), dir.path())
            .connect(ConnectionConfig::sqlite(
                SqliteConnectOptions::new()
                    .filename(dir.path().join("gateway.sqlite"))
                    .create_if_missing(true),
            ))
            .unwrap();
        for sql in [
            "create table nodes(id integer primary key, instance_bridge text, t3_port_last integer)",
            "create table instances(id integer primary key, node_id integer, project_id integer, name text, task_workspace_owner_id integer,
                source_layout text,checkout_path text,source_prepare_id text,branch_override text,status text,first_setup_pending integer,
                created_at text,updated_at text)",
            "create table instance_runtimes(id integer primary key, instance_id integer unique, node_id integer,
                incus_project text, container_name text, bridge_address text, t3_port integer,
                container_server text, runtime_version text, agent_version text, clone_source_instance_id integer,
                power_state text, inner_volume text, idmap_size integer, created_at text, updated_at text)",
            "insert into nodes values (1,'10.4.0.0/29',3999)",
            "insert into instances(id,node_id,project_id,name,task_workspace_owner_id) values (40,1,7,'default',null),(41,1,7,'task-42',42)",
            "insert into instance_runtimes(instance_id,node_id,incus_project,bridge_address,t3_port,inner_volume,idmap_size)
                values (40,1,'orbit-instances-nested','10.4.0.2',null,'inner-40',2000000)",
        ] {
            db.query(sql).statement().await.unwrap();
        }
        let mut tx = db.begin().await.unwrap();
        let copy = reserve(&mut tx, 41, 40, "runtime", "agent")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(copy.bridge_address, "10.4.0.3");
        assert_eq!(copy.t3_port, 3800);
        assert_eq!(copy.inner_volume.as_deref(), Some("inner-41"));
        assert_eq!(copy.idmap_size, Some(2_000_000));
        assert_eq!(
            reserve(&mut tx, 41, 40, "runtime", "agent")
                .await
                .unwrap()
                .unwrap(),
            copy
        );
        let owner = super::super::instance_admission::CopyOwner {
            task: 43,
            project: 7,
        };
        let owned = reserve_owned(&mut tx, owner, 1, 40, "runtime", "agent")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(owned.instance, 42);
        assert!(
            owned
                .checkout
                .ends_with("/orbit-instances-nested_instance-42/rootfs/srv/workspace")
        );
        assert_eq!(owned.runtime.t3_port, 3801);
        assert!(
            reserve_owned(&mut tx, owner, 1, 40, "runtime", "agent")
                .await
                .unwrap()
                .is_err()
        );
        tx.rollback().await.unwrap();
        assert_eq!(
            db.query("select count(*) from instance_runtimes")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            db.query("select t3_port_last from nodes")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(3999)
        );
    }
}
