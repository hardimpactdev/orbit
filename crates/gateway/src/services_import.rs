//! `orbit-gateway import-services <manifest.json> [--dry-run]`: one-time offline registration
//! of already-running production database servers, database connections, database users, and
//! node-owned Docker/systemd Processes into Omega's SQLite DB without restarting any running
//! container or rotating any password. Retired with the other one-off importers in `retire-core`.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db::{self, databases as ddb, processes as pdb};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default)]
    pub servers: Vec<ServerEntry>,
    #[serde(default)]
    pub databases: Vec<DatabaseEntry>,
    #[serde(default)]
    pub users: Vec<UserEntry>,
    #[serde(default)]
    pub processes: Vec<ProcessEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    pub slug: String,
    pub driver: String,
    pub node: String,
    pub tag: String,
    pub port: u16,
    pub address: String,
    #[serde(default)]
    pub bridge_address: Option<String>,
    #[serde(default)]
    pub lan_address: Option<String>,
    #[serde(default)]
    pub root_password: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseEntry {
    pub slug: String,
    pub server: String,
    pub driver: String,
    pub database: String,
    #[serde(default)]
    pub locale: Option<String>,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub acl_rules: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserEntry {
    pub database_slug: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub replication: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessEntry {
    #[serde(default)]
    pub id: Option<i64>,
    pub node: String,
    pub name: String,
    pub runtime: String,
    pub desired_state: String,
    pub status: String,
    pub spec: Map<String, Value>,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Summary {
    pub dry_run: bool,
    pub servers_inserted: Vec<String>,
    pub servers_existing: Vec<String>,
    pub databases_inserted: Vec<String>,
    pub databases_existing: Vec<String>,
    pub users_inserted: Vec<String>,
    pub users_existing: Vec<String>,
    pub processes_inserted: Vec<String>,
    pub processes_existing: Vec<String>,
}

pub fn run(args: Vec<String>) -> Result<()> {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    let rest: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--dry-run")
        .collect();
    let [manifest_path] = rest.as_slice() else {
        bail!("usage: orbit-gateway import-services <manifest.json> [--dry-run]");
    };
    let bytes =
        std::fs::read(Path::new(manifest_path)).with_context(|| format!("read {manifest_path}"))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {manifest_path}"))?;
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let app = crate::app::tool(&db_path, None);
    let summary = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async || {
            crate::app::check_key()?;
            crate::app::migrate().await?;
            apply(&manifest, dry_run)
                .await
                .map_err(|err| laravel::Error::msg(format!("{err:#}")))
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    println!("{}", serde_json::to_string(&summary)?);
    Ok(())
}

pub async fn apply(manifest: &Manifest, dry_run: bool) -> Result<Summary> {
    let now = Utc::now();
    let now_ts = now.to_rfc3339();
    let mut summary = Summary {
        dry_run,
        ..Summary::default()
    };

    for s in &manifest.servers {
        ensure!(
            matches!(s.driver.as_str(), "pgsql" | "mysql" | "redis"),
            "unsupported server driver {} for {}",
            s.driver,
            s.slug
        );
        ensure!(
            db::get_node(&s.node)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .is_some(),
            "node {} does not exist",
            s.node
        );
    }
    for p in &manifest.processes {
        ensure!(
            matches!(p.runtime.as_str(), "docker" | "systemd"),
            "unsupported process runtime {} for {}",
            p.runtime,
            p.name
        );
        ensure!(
            db::get_node(&p.node)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .is_some(),
            "node {} does not exist",
            p.node
        );
    }

    if dry_run {
        let mut planned_servers = std::collections::BTreeSet::new();
        for s in &manifest.servers {
            if ddb::get_server(&s.slug)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .is_some()
            {
                summary.servers_existing.push(s.slug.clone());
            } else {
                summary.servers_inserted.push(s.slug.clone());
            }
            planned_servers.insert(s.slug.as_str());
        }
        let mut planned_dbs = std::collections::BTreeSet::new();
        for d in &manifest.databases {
            ensure!(
                planned_servers.contains(d.server.as_str())
                    || ddb::get_server(&d.server)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .is_some(),
                "server {} missing for database {}",
                d.server,
                d.slug
            );
            if ddb::get_database(&d.slug)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .is_some()
            {
                summary.databases_existing.push(d.slug.clone());
            } else {
                summary.databases_inserted.push(d.slug.clone());
            }
            planned_dbs.insert(d.slug.as_str());
        }
        for u in &manifest.users {
            ensure!(
                planned_dbs.contains(u.database_slug.as_str())
                    || ddb::get_database(&u.database_slug)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?
                        .is_some(),
                "database {} missing for user {}",
                u.database_slug,
                u.username
            );
            let exists = if let Some(conn) = ddb::get_database(&u.database_slug)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
            {
                ddb::list_users(conn.id)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?
                    .iter()
                    .any(|row| row.username == u.username)
            } else {
                false
            };
            let label = format!("{}:{}", u.database_slug, u.username);
            if exists {
                summary.users_existing.push(label);
            } else {
                summary.users_inserted.push(label);
            }
        }
        for p in &manifest.processes {
            let owner = pdb::Owner::Node(p.node.clone());
            let by_name = pdb::find_by_name(&owner, &p.name)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let by_id = match p.id {
                Some(id) => pdb::get_process(id)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                None => None,
            };
            if by_name.is_some() || by_id.is_some() {
                summary.processes_existing.push(p.name.clone());
            } else {
                summary.processes_inserted.push(p.name.clone());
            }
        }
        return Ok(summary);
    }

    let summary = db::transaction(async |_| -> laravel::Result<Summary> {
        let mut out = Summary {
            dry_run: false,
            ..Summary::default()
        };

        for s in &manifest.servers {
            if ddb::get_server(&s.slug).await?.is_some() {
                out.servers_existing.push(s.slug.clone());
                continue;
            }
            let enc_root = match &s.root_password {
                Some(pw) => Some(db::encrypt(pw.clone()).await?),
                None => None,
            };
            db::sql(
                "INSERT INTO database_servers \
                 (slug, driver, node, tag, port, status, created_at, updated_at, root_password, address, bridge_address, lan_address) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, ?6, ?7, ?8, ?9, ?10)",
            )?
            .bind(&s.slug)
            .bind(&s.driver)
            .bind(&s.node)
            .bind(&s.tag)
            .bind(i64::from(s.port))
            .bind(&now_ts)
            .bind(&enc_root)
            .bind(&s.address)
            .bind(&s.bridge_address)
            .bind(&s.lan_address)
            .statement()
            .await?;
            out.servers_inserted.push(s.slug.clone());
        }

        for d in &manifest.databases {
            if ddb::get_database(&d.slug).await?.is_some() {
                out.databases_existing.push(d.slug.clone());
                continue;
            }
            let server = ddb::get_server(&d.server)
                .await?
                .ok_or_else(|| laravel::Error::msg(format!("database server {} missing", d.server)))?;
            let enc_pw = db::encrypt(d.password.clone()).await?;
            db::sql(
                "INSERT INTO database_connections \
                 (slug, driver, server_id, owner_instance_id, database, locale, username, password, status, created_at, updated_at, acl_rules) \
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, 'active', ?8, ?8, ?9)",
            )?
            .bind(&d.slug)
            .bind(&d.driver)
            .bind(server.id)
            .bind(&d.database)
            .bind(&d.locale)
            .bind(&d.username)
            .bind(&enc_pw)
            .bind(&now_ts)
            .bind(&d.acl_rules)
            .statement()
            .await?;
            out.databases_inserted.push(d.slug.clone());
        }

        for u in &manifest.users {
            let conn = ddb::get_database(&u.database_slug).await?.ok_or_else(|| {
                laravel::Error::msg(format!("database {} missing", u.database_slug))
            })?;
            let exists = ddb::list_users(conn.id)
                .await?
                .iter()
                .any(|row| row.username == u.username);
            let label = format!("{}:{}", u.database_slug, u.username);
            if exists {
                out.users_existing.push(label);
                continue;
            }
            let user = ddb::User {
                username: u.username.clone(),
                password: db::encrypt(u.password.clone()).await?,
                read_only: u.read_only,
                replication: u.replication,
                created_at: now,
            };
            ddb::upsert_user(conn.id, &user).await?;
            out.users_inserted.push(label);
        }

        for p in &manifest.processes {
            let owner = pdb::Owner::Node(p.node.clone());
            if pdb::find_by_name(&owner, &p.name).await?.is_some() {
                out.processes_existing.push(p.name.clone());
                continue;
            }
            if let Some(id) = p.id
                && pdb::get_process(id).await?.is_some()
            {
                return Err(laravel::Error::msg(format!(
                    "process id {id} already exists with a different name than {}",
                    p.name
                )));
            }
            let enc_spec = db::encrypt(Value::Object(p.spec.clone())).await?;
            if let Some(id) = p.id {
                db::sql(
                    "INSERT INTO processes \
                     (id, node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy) \
                     VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?8, 0)",
                )?
                .bind(id)
                .bind(&p.node)
                .bind(&p.name)
                .bind(&p.runtime)
                .bind(&enc_spec)
                .bind(&p.desired_state)
                .bind(&p.status)
                .bind(&now_ts)
                .statement()
                .await?;
            } else {
                db::sql(
                    "INSERT INTO processes \
                     (node, instance_id, project_process_id, name, runtime, spec, desired_state, status, runtime_status, created_at, updated_at, project_copy) \
                     VALUES (?1, NULL, NULL, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?7, 0)",
                )?
                .bind(&p.node)
                .bind(&p.name)
                .bind(&p.runtime)
                .bind(&enc_spec)
                .bind(&p.desired_state)
                .bind(&p.status)
                .bind(&now_ts)
                .statement()
                .await?;
            }
            out.processes_inserted.push(p.name.clone());
        }

        Ok(out)
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;
    use serde_json::json;

    #[laravel::test(app = crate::app::testing)]
    async fn dry_run_and_idempotent_import_encrypt_and_register_services(_app: Application) {
        let now = Utc::now();
        db::insert_node("services", "h", &[], now).await.unwrap();
        db::access::set_address("services", Some("10.44.0.3"))
            .await
            .unwrap();
        db::sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")
            .unwrap()
            .bind("services")
            .bind("10.0.0.6")
            .statement()
            .await
            .unwrap();

        let manifest: Manifest = serde_json::from_value(json!({
            "servers": [
                {
                    "slug": "services-postgres",
                    "driver": "pgsql",
                    "node": "services",
                    "tag": "18",
                    "port": 5434,
                    "address": "10.44.0.3",
                    "lan_address": "10.0.0.6",
                    "root_password": "pg-root-secret"
                },
                {
                    "slug": "services-valkey",
                    "driver": "redis",
                    "node": "services",
                    "tag": "8.1",
                    "port": 6379,
                    "address": "10.44.0.3",
                    "root_password": "vk-root-secret"
                }
            ],
            "databases": [
                {
                    "slug": "mealou",
                    "server": "services-postgres",
                    "driver": "pgsql",
                    "database": "mealou",
                    "username": "mealou",
                    "password": "mealou-db-secret"
                },
                {
                    "slug": "mealou-prod-valkey",
                    "server": "services-valkey",
                    "driver": "redis",
                    "database": "0",
                    "username": "mealou-prod-valkey",
                    "password": "mealou-vk-secret"
                }
            ],
            "users": [
                {
                    "database_slug": "mealou",
                    "username": "ps_mealou",
                    "password": "ps-secret",
                    "read_only": false,
                    "replication": true
                }
            ],
            "processes": [
                {
                    "id": 267,
                    "node": "services",
                    "name": "powersync-mealou",
                    "runtime": "docker",
                    "desired_state": "running",
                    "status": "active",
                    "spec": {
                        "image": format!("powersync@sha256:{}", "a".repeat(64)),
                        "ports": ["10.0.0.6:8095:8080", "10.44.0.3:8095:8080"],
                        "restart_policy": "unless-stopped"
                    }
                }
            ]
        }))
        .unwrap();

        let dry = apply(&manifest, true).await.unwrap();
        assert!(dry.dry_run);
        assert_eq!(
            dry.servers_inserted,
            vec!["services-postgres", "services-valkey"]
        );
        assert!(
            ddb::get_server("services-postgres")
                .await
                .unwrap()
                .is_none()
        );

        let first = apply(&manifest, false).await.unwrap();
        assert!(!first.dry_run);
        assert_eq!(first.servers_inserted.len(), 2);
        assert_eq!(first.databases_inserted.len(), 2);
        assert_eq!(first.users_inserted, vec!["mealou:ps_mealou"]);
        assert_eq!(first.processes_inserted, vec!["powersync-mealou"]);

        let pg = ddb::get_server("services-postgres").await.unwrap().unwrap();
        assert_eq!(pg.lan_address.as_deref(), Some("10.0.0.6"));
        assert_eq!(
            ddb::admin_password(pg.id).await.unwrap().unwrap().as_str(),
            "pg-root-secret"
        );
        let db_row = ddb::get_database("mealou").await.unwrap().unwrap();
        assert_eq!(db_row.password.as_str(), "mealou-db-secret");
        let users = ddb::list_users(db_row.id).await.unwrap();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].username, "ps_mealou");
        assert!(users[0].replication);
        let proc_row = pdb::get_process(267).await.unwrap().unwrap();
        assert_eq!(proc_row.name, "powersync-mealou");
        assert_eq!(proc_row.status, "active");

        let second = apply(&manifest, false).await.unwrap();
        assert!(second.servers_inserted.is_empty());
        assert_eq!(second.servers_existing.len(), 2);
        assert!(second.databases_inserted.is_empty());
        assert_eq!(second.databases_existing.len(), 2);
        assert!(second.users_inserted.is_empty());
        assert_eq!(second.users_existing.len(), 1);
        assert!(second.processes_inserted.is_empty());
        assert_eq!(second.processes_existing.len(), 1);
    }
}
