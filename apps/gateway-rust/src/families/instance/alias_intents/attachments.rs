use std::{collections::BTreeMap, net::Ipv4Addr};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Shared {
    prefix: String,
    network: String,
    driver: String,
    database: Option<String>,
    path: Option<String>,
    host: Option<String>,
    port: Option<i64>,
    username: Option<String>,
    password: Option<String>,
    server_status: Option<String>,
    server_lan: Option<String>,
    consumer_status: String,
    consumer_lan: Option<String>,
}

pub(super) struct SharedEnvironment {
    pub(super) values: BTreeMap<String, String>,
    pub(super) forget: Vec<String>,
}

/// Link only explicitly shared attachments, preserving their prefix and transport.
/// Capture their environment on the key-holding worker in the same writer.
pub(super) async fn shared(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    source: i64,
) -> laravel::Result<Result<SharedEnvironment, Answer>> {
    let now = crate::engine::now();
    tx.query(
        "insert into database_connection_targets
            (instance_id,database_connection_id,prefix,network,shared,created_at,updated_at)
         select ?,database_connection_id,prefix,network,1,?,?
         from database_connection_targets where instance_id=? and shared=1 order by id
         on conflict(instance_id,prefix) do update set
            database_connection_id=excluded.database_connection_id,network=excluded.network,
            shared=1,updated_at=excluded.updated_at",
    )
    .bind(instance)
    .bind(&now)
    .bind(&now)
    .bind(source)
    .statement()
    .await?;
    let attachments = tx.query(
        "select t.prefix,t.network,c.driver,c.database,c.path,c.host,c.port,c.username,c.password,
                server_node.status as server_status,server_node.lan_ip as server_lan,
                consumer.status as consumer_status,consumer.lan_ip as consumer_lan
         from database_connection_targets t join database_connections c on c.id=t.database_connection_id
         join instances i on i.id=t.instance_id join nodes consumer on consumer.id=i.node_id
         left join database_servers s on s.id=c.database_server_id
         left join nodes server_node on server_node.id=s.node_id
         where t.instance_id=? and t.shared=1 order by t.id",
    ).bind(instance).select_as::<Shared>().await?;
    let mut result = SharedEnvironment {
        values: BTreeMap::new(),
        forget: Vec::new(),
    };
    for attachment in attachments {
        if let Err(answer) = project(attachment, &mut result) {
            return Ok(Err(answer));
        }
    }
    Ok(Ok(result))
}

fn project(attachment: Shared, result: &mut SharedEnvironment) -> Result<(), Answer> {
    let key = |suffix| format!("{}_{suffix}", attachment.prefix);
    let secure = matches!(attachment.driver.as_str(), "mysql" | "pgsql");
    let password = attachment
        .password
        .as_deref()
        .map(laravel::crypt::decrypt_string)
        .transpose()
        .map_err(|_| super::clone_environment::unreadable())?;
    let mut set = |suffix, value: Option<String>| {
        let key = key(suffix);
        match value {
            Some(value) => {
                result.values.insert(key, value);
            }
            None => {
                result.values.remove(&key);
                result.forget.push(key);
            }
        }
    };
    let (host, port, database) = if attachment.driver == "sqlite" {
        (None, None, Some(attachment.path.unwrap_or_default()))
    } else {
        let host = match attachment.network.as_str() {
            "wireguard" => attachment.host.unwrap_or_default(),
            "lan" => {
                let ipv4 = |address: &str| address.parse::<Ipv4Addr>().is_ok();
                let lan = attachment.server_lan.filter(|address| ipv4(address));
                if attachment.server_status.as_deref() != Some("active")
                    || attachment.consumer_status != "active"
                    || !attachment.consumer_lan.as_deref().is_some_and(ipv4)
                    || lan.is_none()
                {
                    return Err(error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "database.lan_unavailable",
                        "Both Nodes must be active with an IPv4 LAN address.",
                        json!([]),
                    ));
                }
                lan.unwrap_or_default()
            }
            _ => {
                return Err(error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The network must be wireguard or lan.",
                    json!([]),
                ));
            }
        };
        (
            Some(host),
            Some(attachment.port.unwrap_or_default().to_string()),
            attachment.database,
        )
    };
    let required = |value: Option<String>| {
        if secure {
            Some(value.unwrap_or_default())
        } else {
            value
        }
    };
    set("CONNECTION", Some(attachment.driver));
    set("HOST", host);
    set("PORT", port);
    set("DATABASE", required(database));
    set("USERNAME", required(attachment.username));
    set("PASSWORD", required(password));
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct SqliteSource {
    path: Option<String>,
    checkout_path: String,
    user: String,
}

#[derive(laravel::db::FromRow)]
struct SqliteOwner {
    id: i64,
    owner_instance_id: Option<i64>,
    path: Option<String>,
    driver: String,
}

#[allow(dead_code, reason = "Used by clone provisioning admission")]
pub(crate) struct SqliteAttachment {
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) intent: serde_json::Value,
}

/// Capture the clone's database record and the stock SQLite copy intent.
#[allow(dead_code, reason = "Used by clone provisioning admission")]
pub(crate) async fn sqlite(
    tx: &mut AnyTransaction<'_>,
    source: i64,
    instance: i64,
    source_ssh: &serde_json::Value,
    target_ssh: &serde_json::Value,
) -> laravel::Result<Result<Option<SqliteAttachment>, Answer>> {
    let source = tx
        .query(
            "select c.path,i.checkout_path,n.user from database_connection_targets t
         join database_connections c on c.id=t.database_connection_id
         join instances i on i.id=t.instance_id join nodes n on n.id=i.node_id
         where t.instance_id=? and t.prefix='DB' and c.driver='sqlite'",
        )
        .bind(source)
        .select_one_as::<SqliteSource>()
        .await?;
    let Some(source) = source else {
        return Ok(Ok(None));
    };
    let Some(relative) = source
        .path
        .as_deref()
        .and_then(|path| sqlite_relative(path, &source.checkout_path))
    else {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "instance.database_clone_unsupported",
            "The default Instance's SQLite database is not inside its checkout.",
            json!([]),
        )));
    };
    #[derive(laravel::db::FromRow)]
    struct Clone {
        node_id: i64,
        checkout_path: String,
        slug: String,
        user: String,
    }
    let instance_row = tx
        .query(
            "select i.node_id,i.checkout_path,p.slug || '-' || i.name as slug,n.user
         from instances i join projects p on p.id=i.project_id
         join nodes n on n.id=i.node_id where i.id=?",
        )
        .bind(instance)
        .select_one_as::<Clone>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let slug = owned_slug(&instance_row.slug);
    let path = format!(
        "{}/{}",
        instance_row.checkout_path.trim_end_matches('/'),
        relative
    );
    let now = crate::engine::now();
    tx.query(
        "insert into database_connections (slug,driver,node_id,owner_instance_id,path,created_at,updated_at)
         values (?,'sqlite',?,?,?,?,?) on conflict(slug) do nothing",
    ).bind(&slug).bind(instance_row.node_id).bind(instance).bind(&path)
        .bind(&now).bind(&now).statement().await?;
    let owner = tx
        .query("select id,owner_instance_id,path,driver from database_connections where slug=?")
        .bind(&slug)
        .select_one_as::<SqliteOwner>()
        .await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    if owner.owner_instance_id != Some(instance)
        || owner.path.as_deref() != Some(&path)
        || owner.driver != "sqlite"
    {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.database_slug_taken",
            "The database connection slug for this Instance belongs to another owner.",
            json!([]),
        )));
    }
    tx.query(
        "insert into database_connection_targets
            (instance_id,database_connection_id,prefix,network,shared,created_at,updated_at)
         values (?,?,'DB','wireguard',0,?,?)
         on conflict(instance_id,prefix) do update set
            database_connection_id=excluded.database_connection_id,network='wireguard',updated_at=excluded.updated_at",
    ).bind(instance).bind(owner.id).bind(&now).bind(&now).statement().await?;
    Ok(Ok(Some(SqliteAttachment {
        intent: json!({
            "candidate":{"ssh_execution":source_ssh},
            "ssh_execution":target_ssh,
            "user":instance_row.user,
            "sqlite":{
                "source":source.path,
                "user":source.user,
                "snapshot":format!("/tmp/orbit-create-sqlite-{instance}.sqlite"),
                "target":path,
            },
        }),
        environment: BTreeMap::from([
            ("DB_CONNECTION".into(), "sqlite".into()),
            ("DB_DATABASE".into(), path),
        ]),
    })))
}

fn owned_slug(slug: &str) -> String {
    if slug.len() <= 63 {
        return slug.to_owned();
    }
    let digest = hex::encode(crate::firewall_list::sha1(slug.as_bytes()));
    let mut end = 54;
    while !slug.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}-{}", slug[..end].trim_end_matches('-'), &digest[..8])
}

fn sqlite_relative<'a>(path: &'a str, checkout: &str) -> Option<&'a str> {
    if path.contains("//") || path.split('/').any(|piece| matches!(piece, "." | "..")) {
        return None;
    }
    path.strip_prefix(checkout.trim_end_matches('/'))?
        .strip_prefix('/')
}

#[cfg(test)]
mod tests {
    use super::{owned_slug, sqlite_relative};

    #[test]
    fn sqlite_source_must_be_inside_the_default_checkout() {
        assert_eq!(
            sqlite_relative("/srv/default/database/database.sqlite", "/srv/default/"),
            Some("database/database.sqlite"),
        );
        for path in [
            "/srv/default-other/database.sqlite",
            "/srv/default/../database.sqlite",
            "/srv/default/./database.sqlite",
            "/srv/default//database.sqlite",
        ] {
            assert_eq!(sqlite_relative(path, "/srv/default"), None);
        }
    }

    #[test]
    fn owned_slug_matches_the_php_length_and_hash() {
        assert_eq!(owned_slug("project-work"), "project-work");
        let project = "a".repeat(53);
        let slug = format!("{project}-instance-long");
        assert_eq!(owned_slug(&slug), format!("{project}-0b8039db"));
    }
}

const MANAGED_SUFFIXES: [&str; 6] = [
    "CONNECTION",
    "HOST",
    "PORT",
    "DATABASE",
    "USERNAME",
    "PASSWORD",
];
const REVERB_KEYS: [&str; 7] = [
    "BROADCAST_CONNECTION",
    "REVERB_APP_ID",
    "REVERB_APP_KEY",
    "REVERB_APP_SECRET",
    "REVERB_HOST",
    "REVERB_PORT",
    "REVERB_SCHEME",
];

#[derive(laravel::db::FromRow)]
struct SourceAttachment {
    prefix: String,
    driver: String,
    shared: bool,
}

/// Capture the key names used by the native seed merge. The default's
/// private credentials cannot cross into a clone under a different key.
#[allow(
    dead_code,
    reason = "The Conn create alias places this in the provisioning envelope"
)]
pub(crate) async fn seed_merge(
    tx: &mut AnyTransaction<'_>,
    source: i64,
    instance: i64,
    owned: &[String],
    shared: &[String],
) -> laravel::Result<serde_json::Value> {
    use std::collections::BTreeSet;

    let attachments = tx
        .query(
            "select t.prefix,c.driver,t.shared from database_connection_targets t
         join database_connections c on c.id=t.database_connection_id
         where t.instance_id=? order by t.id",
        )
        .bind(source)
        .select_as::<SourceAttachment>()
        .await?;
    let mut drop = BTreeSet::new();
    let mut guard = BTreeSet::new();
    for attachment in attachments
        .into_iter()
        .filter(|attachment| !attachment.shared)
    {
        let key = |suffix| format!("{}_{suffix}", attachment.prefix);
        drop.extend(MANAGED_SUFFIXES.into_iter().chain(["URL"]).map(key));
        guard.extend(["USERNAME", "PASSWORD"].into_iter().map(key));
        if attachment.driver != "redis" {
            guard.insert(key("DATABASE"));
        }
    }
    if tx
        .query("select id from websocket_app_targets where instance_id=? limit 1")
        .bind(source)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        drop.extend(REVERB_KEYS.map(str::to_owned));
        guard.insert("REVERB_APP_SECRET".into());
    }
    let from = domain(tx, source).await?.into_iter().collect::<Vec<_>>();
    let to = domain(tx, instance).await?;
    let own: BTreeSet<_> = owned.iter().chain(shared).cloned().collect();
    let shared: BTreeSet<_> = shared.iter().cloned().collect();
    Ok(json!({
        "own":own, "drop":drop, "guard":guard, "shared":shared,
        "hosts":{"from":from,"to":to}
    }))
}

async fn domain(tx: &mut AnyTransaction<'_>, instance: i64) -> laravel::Result<Option<String>> {
    tx.query(
        "select r.domain from routes r join route_targets t on t.route_id=r.id
         where t.instance_id=? and r.web_root is null order by r.id limit 1",
    )
    .bind(instance)
    .scalar()
    .await
}
