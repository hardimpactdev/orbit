//! Credential-free server intents for an Instance's owned database removal.

use std::collections::BTreeMap;

use laravel::db::AnyTransaction;
use serde_json::{Value, json};

#[derive(laravel::db::FromRow)]
struct Connection {
    server: i64,
    node: i64,
    driver: String,
    host: Option<String>,
    port: i64,
    default_open: bool,
    process_id: Option<i64>,
    process_name: Option<String>,
    database: Option<String>,
    username: Option<String>,
    test_database: Option<String>,
    test_processes: Option<i64>,
    create_busy: bool,
    worker_busy: bool,
    ownership_conflict: bool,
}

struct Plan {
    server: i64,
    node: i64,
    driver: String,
    container: Option<String>,
    host: Option<String>,
    port: i64,
    default_open: bool,
    databases: Vec<String>,
    owners: BTreeMap<String, String>,
    users: Vec<String>,
}

pub(crate) async fn capture(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    connection_ids: &[i64],
) -> laravel::Result<Vec<Value>> {
    let ids = serde_json::to_string(connection_ids)?;
    let server_required = || laravel::abort_with(422, "database.server_required");
    let conflict = || laravel::abort_with(409, "database.ownership_unproven");
    let mut plans: Vec<Plan> = Vec::new();
    for &id in connection_ids {
        let c = tx.query(
            "select s.id as server,s.node_id as node,s.driver,n.wireguard_ip as host,s.port,s.default_open,
                    p.id as process_id,p.name as process_name,c.database,c.username,c.test_database,c.test_processes,
                    exists(select 1 from operations o where
                        o.target_type='database_server' and o.target_id=s.id
                         and o.kind in ('database.create','database_user.create')
                         and o.status in ('queued','running','waiting')) as create_busy,
                    exists(select 1 from operations o where o.lock_key='database_server:'||s.id
                         and o.kind in ('database.create','database.destroy','database.import')
                         and json_extract(o.state,'$.engine.owner')='rust'
                         and (o.status in ('queued','running','waiting') or json_extract(o.state,'$.engine.hold_resource')=1)) as worker_busy,
                    exists(select 1 from operations o where o.kind='database.create' and o.status='failed'
                        and o.target_type='database_server' and o.target_id=s.id
                        and o.error_code='database.name_conflict' and json_extract(o.state,'$.engine.owner')='rust'
                        and json_extract(o.input,'$.connection_id')=c.id) as ownership_conflict
             from database_connections c join database_servers s on s.id=c.database_server_id
             join nodes n on n.id=s.node_id left join processes p on p.id=s.process_id
             where c.id=? and c.owner_instance_id=?")
            .bind(id).bind(instance).select_one_as::<Connection>().await?.ok_or_else(server_required)?;
        if c.worker_busy {
            return Err(laravel::abort_with(409, "operation.target_busy"));
        }
        if c.create_busy {
            return Err(laravel::abort_with(409, "database.server_in_use"));
        }
        if c.ownership_conflict {
            return Err(conflict());
        }

        let users = tx.query(
            "with names as (
                select c.id as connection_id,c.username,0 as rank,0 as user_id from database_connections c
                where c.database_server_id=? and c.username is not null
                union all select u.database_connection_id,u.username,1,u.id from database_users u
                join database_connections c on c.id=u.database_connection_id where c.database_server_id=?
             )
             select owned.username from names owned where owned.connection_id=?
             and not exists(select 1 from names remaining where remaining.username=owned.username
               and remaining.connection_id not in (select value from json_each(?)))
             order by owned.rank,owned.user_id")
            .bind(c.server).bind(c.server).bind(id).bind(&ids)
            .select_as::<(String,)>().await?;

        let names = names(&c)?;
        let position = plans.iter().position(|plan| plan.server == c.server);
        let plan = if let Some(position) = position {
            &mut plans[position]
        } else {
            let container = container_name(c.process_id, c.process_name)?;
            plans.push(Plan {
                server: c.server,
                node: c.node,
                driver: c.driver,
                container,
                host: c.host,
                port: c.port,
                default_open: c.default_open,
                databases: Vec::new(),
                owners: BTreeMap::new(),
                users: Vec::new(),
            });
            plans.last_mut().expect("new server plan")
        };
        let owner = c.username.as_deref().unwrap_or_default();
        for name in names {
            if let Some(previous) = plan.owners.get(&name) {
                if previous != owner {
                    return Err(conflict());
                }
            } else {
                plan.owners.insert(name.clone(), owner.to_owned());
                plan.databases.push(name);
            }
        }
        for (user,) in users {
            if !matches!(user.as_str(), "" | "default")
                && !super::user_create::reserved(&plan.driver, &user)
                && !plan.users.contains(&user)
            {
                plan.users.push(user);
            }
        }
    }
    Ok(plans
        .into_iter()
        .map(|plan| {
            json!({
                "server_id":plan.server, "node_id":plan.node,
                "intent":{"driver":plan.driver,"container":plan.container,"host":plan.host,
                    "port":plan.port,"default_open":plan.default_open,"databases":plan.databases,
                    "owners":plan.owners,"users":plan.users},
            })
        })
        .collect())
}

fn container_name(id: Option<i64>, name: Option<String>) -> laravel::Result<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    let safe = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let name = name
        .filter(|name| {
            name.bytes().next().is_some_and(safe)
                && name.bytes().next_back().is_some_and(safe)
                && name.bytes().all(|byte| safe(byte) || byte == b'-')
        })
        .filter(|_| id > 0)
        .ok_or_else(|| laravel::abort_with(409, "database.removal_conflict"))?;
    Ok(Some(format!("orbit-process-{id}-{name}")))
}

fn names(c: &Connection) -> laravel::Result<Vec<String>> {
    const SYSTEM: &[&str] = &[
        "mysql",
        "sys",
        "performance_schema",
        "information_schema",
        "postgres",
    ];
    let refuse = || laravel::abort_with(422, "database.system_database");
    if c.driver == "redis" {
        return Ok(Vec::new());
    }
    let mut names: Vec<_> = c.database.iter().cloned().collect();
    if let Some(prefix) = &c.test_database {
        let normalized = prefix.to_ascii_lowercase();
        if normalized.starts_with("template")
            || SYSTEM
                .iter()
                .chain(&["template"])
                .any(|system| system.starts_with(&normalized))
        {
            return Err(refuse());
        }
        names.push(prefix.clone());
        if let Some(count) = c.test_processes {
            if !(1..=32).contains(&count) {
                return Err(laravel::abort_with(422, "validation.failed"));
            }
            names.extend((1..=count).map(|token| format!("{prefix}_test_{token}")));
        }
    }
    if names.iter().any(|name| {
        let name = name.to_ascii_lowercase();
        SYSTEM.contains(&name.as_str()) || name.starts_with("template")
    }) {
        return Err(refuse());
    }
    Ok(names)
}
