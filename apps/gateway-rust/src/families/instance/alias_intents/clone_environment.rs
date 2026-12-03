use std::collections::BTreeMap;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde::Deserialize;
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Template {
    name: String,
    is_laravel: Option<bool>,
    entries: Option<String>,
    domain: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct StoredValue {
    env_key: String,
    env_value: String,
}

#[derive(Deserialize)]
struct Entry {
    key: String,
    value: String,
    removed: bool,
}

pub(crate) struct SeededEnvironment {
    pub(crate) keys: Vec<String>,
    pub(crate) own_keys: Vec<String>,
    pub(crate) shared_keys: Vec<String>,
    pub(crate) mail_mailer: Option<String>,
}

/// Merge the template, stored retry values, and the clone's admitted attachments
/// on the key-holding worker. Only key names enter the Operation input.
pub(crate) async fn seed_detailed(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    source: i64,
    owned: &BTreeMap<String, String>,
    forget: &[String],
) -> laravel::Result<Result<SeededEnvironment, Answer>> {
    let template = tx.query("select p.name,p.is_laravel,t.entries,
        (select r.domain from routes r join route_targets a on a.route_id=r.id
         where a.instance_id=i.id and r.web_root is null order by r.id limit 1) as domain
        from instances i join projects p on p.id=i.project_id
        join instance_runtimes runtime on runtime.instance_id=i.id and runtime.clone_source_instance_id=?
        left join project_environment_templates t on t.project_id=p.id where i.id=?")
        .bind(source).bind(instance).select_one_as::<Template>().await?
        .ok_or_else(|| crate::engine::fail("engine.instance_plan_mismatch"))?;
    let entries: Vec<Entry> = template
        .entries
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| crate::engine::fail("env.configuration_unreadable"))?
        .unwrap_or_default();
    let mut values: BTreeMap<_, _> = entries
        .into_iter()
        .filter(|entry| !entry.removed)
        .map(|entry| (entry.key, entry.value))
        .collect();
    for row in tx
        .query("select env_key,env_value from instance_environment_values where instance_id=?")
        .bind(instance)
        .select_as::<StoredValue>()
        .await?
    {
        let Ok(value) = laravel::crypt::decrypt_string(&row.env_value) else {
            return Ok(Err(unreadable()));
        };
        values.insert(row.env_key, value);
    }
    for key in forget {
        values.remove(key);
    }
    values.extend(
        owned
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    let shared = match super::attachments::shared(tx, instance, source).await? {
        Ok(shared) => shared,
        Err(answer) => return Ok(Err(answer)),
    };
    let shared_keys: Vec<String> = shared.values.keys().cloned().collect();
    let mut own_keys: std::collections::BTreeSet<String> = owned
        .keys()
        .chain(forget.iter())
        .chain(shared.forget.iter())
        .chain(shared_keys.iter())
        .cloned()
        .collect();
    for key in shared.forget {
        values.remove(&key);
    }
    values.extend(shared.values);
    values.entry("APP_NAME".into()).or_insert(template.name);
    values
        .entry("APP_ENV".into())
        .or_insert_with(|| "development".into());
    values
        .entry("APP_DEBUG".into())
        .or_insert_with(|| "true".into());
    if template.is_laravel == Some(true) && template.domain.is_some() {
        values.insert("APP_URL".into(), "https://{{instance.domain}}".into());
        own_keys.insert("APP_URL".into());
    }
    let key = values.entry("APP_KEY".into()).or_default();
    if key.is_empty() {
        if let Some(ciphertext) = tx.query("select env_value from instance_environment_values where instance_id=? and env_key='APP_KEY'")
            .bind(source).scalar::<String>().await?
        {
            let Ok(existing) = laravel::crypt::decrypt_string(&ciphertext) else {
                return Ok(Err(unreadable()));
            };
            *key = existing;
        }
        if key.is_empty() && template.is_laravel == Some(true) {
            let mut random = [0; 32];
            getrandom::fill(&mut random)
                .map_err(|_| crate::engine::fail("env.configuration_unavailable"))?;
            *key = format!("base64:{}", STANDARD.encode(random));
        }
    }

    let mail_mailer = values.get("MAIL_MAILER").cloned();
    let entries: Vec<_> = values
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if let Err(answer) = super::super::environment::put_many(tx, instance, &entries).await? {
        return Ok(Err(answer));
    }
    Ok(Ok(SeededEnvironment {
        keys: values.into_keys().collect(),
        own_keys: own_keys.into_iter().collect(),
        shared_keys,
        mail_mailer,
    }))
}

/// Merge the template, stored retry values, and the clone's admitted attachments
/// on the key-holding worker. Only key names enter the Operation input.
#[allow(dead_code, reason = "Existing tests call seed directly")]
pub(crate) async fn seed(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    source: i64,
    owned: &BTreeMap<String, String>,
    forget: &[String],
) -> laravel::Result<Result<Vec<String>, Answer>> {
    Ok(seed_detailed(tx, instance, source, owned, forget)
        .await?
        .map(|seeded| seeded.keys))
}

pub(super) fn unreadable() -> Answer {
    error(
        StatusCode::CONFLICT,
        "env.configuration_unreadable",
        "The stored Instance environment configuration cannot be read.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::crypt::{Cipher, Encrypter};

    #[tokio::test]
    async fn clone_keeps_the_seed_key_and_uses_its_own_attachment_values() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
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
                    "create table projects (id integer primary key,name text,is_laravel integer)",
                    "create table instances (id integer primary key,project_id integer)",
                    "create table instance_runtimes (instance_id integer,clone_source_instance_id integer)",
                    "create table project_environment_templates (project_id integer,entries text)",
                    "create table routes (id integer,domain text,web_root text)",
                    "create table route_targets (route_id integer,instance_id integer)",
                    "create table instance_environment_values (instance_id integer,env_key text,env_value text,
                     created_at text,updated_at text,unique(instance_id,env_key))",
                    "create table nodes (id integer primary key,status text,lan_ip text)",
                    "alter table instances add column node_id integer default 4",
                    "insert into nodes values (4,'active','192.0.2.4')",
                    "create table database_servers (id integer primary key,node_id integer)",
                    "create table database_connections (id integer primary key,database_server_id integer,driver text,
                        database text,path text,host text,port integer,username text,password text)",
                    "create table database_connection_targets (id integer primary key,instance_id integer,database_connection_id integer,
                        prefix text,network text,shared integer,created_at text,updated_at text,unique(instance_id,prefix))",
                    "create table websocket_app_targets (id integer primary key,instance_id integer)",
                    "insert into websocket_app_targets values (1,2)",
                    "insert into database_connections values (7,null,'redis','0',null,'10.44.0.7',6379,null,null),
                        (8,null,'sqlite',null,'/not-shared',null,null,null,null)",
                    "insert into database_connection_targets (instance_id,database_connection_id,prefix,network,shared)
                        values (2,7,'SHARED','wireguard',1),(2,8,'PRIVATE','wireguard',0)",
                    "insert into projects values (1,'Fixture',1)",
                    "insert into instances (id,project_id) values (2,1),(3,1)",
                    "insert into instance_runtimes values (3,2)",
                    "insert into routes values (7,'work.orbit',null)",
                    "insert into route_targets values (7,3)",
                    r#"insert into project_environment_templates values
                        (1,'[{"key":"DB_DATABASE","value":"template","removed":false},
                        {"key":"DB_URL","value":"ignored","removed":false}]')"#,
                ] {
                    db.query(statement).statement().await?;
                }
                let mut tx = db.begin().await?;
                super::super::super::environment::put_many(&mut tx, 2, &[("APP_KEY", "seed-key")])
                    .await?
                    .unwrap();
                let keys = seed(
                    &mut tx,
                    3,
                    2,
                    &BTreeMap::from([("DB_DATABASE".into(), "clone".into())]),
                    &["DB_URL".into()],
                )
                .await?
                .unwrap();
                assert_eq!(
                    keys,
                    ["APP_DEBUG", "APP_ENV", "APP_KEY", "APP_NAME", "APP_URL", "DB_DATABASE",
                        "SHARED_CONNECTION", "SHARED_DATABASE", "SHARED_HOST", "SHARED_PORT"]
                );
                for (key, expected) in [
                    ("APP_KEY", "seed-key"),
                    ("DB_DATABASE", "clone"),
                    ("SHARED_HOST", "10.44.0.7"),
                    ("APP_URL", "https://{{instance.domain}}"),
                ] {
                    let stored = tx.query("select env_value from instance_environment_values where instance_id=3 and env_key=?")
                        .bind(key).scalar::<String>().await?.unwrap();
                    assert!(laravel::crypt::decrypt_string(&stored)? == expected);
                }
                let merge = super::super::attachments::seed_merge(
                    &mut tx,2,3,&["DB_DATABASE".into()],&["SHARED_DATABASE".into()]
                ).await?;
                assert_eq!(merge["own"],json!(["DB_DATABASE","SHARED_DATABASE"]));
                assert_eq!(merge["shared"],json!(["SHARED_DATABASE"]));
                let drop = merge["drop"].as_array().unwrap();
                assert!(drop.contains(&json!("PRIVATE_URL")));
                assert!(drop.contains(&json!("REVERB_APP_SECRET")));
                assert!(!drop.contains(&json!("SHARED_DATABASE")));
                assert_eq!(merge["guard"],json!(["PRIVATE_DATABASE","PRIVATE_PASSWORD","PRIVATE_USERNAME","REVERB_APP_SECRET"]));
                assert_eq!(merge["hosts"],json!({"from":[],"to":"work.orbit"}));
                assert_eq!(
                    tx.query("select prefix from database_connection_targets where instance_id=3")
                        .scalar::<String>().await?.as_deref(),
                    Some("SHARED"),
                );
                for statement in [
                    "alter table projects add column slug text default 'fixture'",
                    "alter table instances add column name text",
                    "alter table instances add column checkout_path text",
                    "alter table nodes add column user text default 'orbit'",
                    "alter table database_connections add column slug text",
                    "alter table database_connections add column node_id integer",
                    "alter table database_connections add column owner_instance_id integer",
                    "alter table database_connections add column created_at text",
                    "alter table database_connections add column updated_at text",
                    "create unique index connection_slugs on database_connections(slug)",
                    "update instances set name='default',checkout_path='/srv/default' where id=2",
                    "update instances set name='work',checkout_path='/srv/work' where id=3",
                    "update database_connections set path='/srv/default/database/test.sqlite' where id=8",
                    "insert into database_connection_targets (instance_id,database_connection_id,prefix,network,shared)
                     values (2,8,'DB','wireguard',0)",
                ] {
                    tx.query(statement).statement().await?;
                }
                let ssh = json!({"host":"192.0.2.4"});
                for _ in 0..2 {
                    let capture = super::super::attachments::sqlite(&mut tx, 2, 3, &ssh, &ssh)
                        .await?.unwrap().unwrap();
                    assert_eq!(capture.environment["DB_DATABASE"], "/srv/work/database/test.sqlite");
                    assert_eq!(capture.intent["sqlite"], json!({
                        "source":"/srv/default/database/test.sqlite",
                        "target":"/srv/work/database/test.sqlite",
                        "snapshot":"/tmp/orbit-create-sqlite-3.sqlite",
                        "user":"orbit",
                    }));
                }
                assert_eq!(
                    tx.query("select count(*) from database_connections where owner_instance_id=3")
                        .scalar::<i64>().await?,
                    Some(1),
                );
                Ok(())
            })
            .await
    }
}
