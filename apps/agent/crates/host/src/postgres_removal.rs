//! Guarded reads and removals in a single authenticated PostgreSQL cluster.

use std::path::Path;

use orbit_executor_core::order::VerifiedOrder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::{error::SqlState, Client};

use crate::database_run::{self, Login, Run, Target};
use crate::postgres_create::{attempt_tag, tagged_role, Cluster};
use crate::postgres_managed::{check_login, login_service, query_failed, validate_names, within};
use crate::{invalid, Failure};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    run: Target,
    database: String,
    owner: String,
    #[serde(default)]
    identity: Option<Identity>,
    #[serde(default)]
    fence_before_check: bool,
    #[serde(default)]
    confirm_role_absence: bool,
    fence_journal: Option<Journal>,
    create_binding: Option<CreateBinding>,
    #[serde(rename = "sealed")]
    _sealed: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CreateBinding {
    attempt: String,
    cluster: Option<Cluster>,
    role_oid: Option<u32>,
    database_oid: Option<u32>,
}

impl CreateBinding {
    fn validate(&self) -> Result<(), Failure> {
        attempt_tag(Some(&self.attempt))?;
        if self.role_oid.is_some_and(|oid| oid < 16384)
            || self.database_oid.is_some_and(|oid| oid < 16384)
            || (self.role_oid.is_some() && self.cluster.is_none())
            || (self.database_oid.is_some() && self.role_oid.is_none())
        {
            return Err(stale());
        }
        Ok(())
    }

    async fn owns_role(&self, client: &Client, owner: &str, oid: u32) -> Result<(), Failure> {
        if self.role_oid != Some(oid) || tagged_role(client, owner, &self.attempt).await? != Some(oid) {
            return Err(stale());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: String,
    table: String,
}

impl Journal {
    fn relation(&self) -> String {
        format!(r#""{}"."{}""#, self.schema, self.table)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Identity {
    pub(crate) system_id: String,
    pub(crate) epoch: i64,
    pub(crate) database_oid: u32,
    pub(crate) role_oid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Resource {
    Database,
    Role,
}

fn stale() -> Failure {
    Failure::new(
        "postgres.identity_mismatch",
        "the PostgreSQL resource identity did not match",
    )
}

fn in_use() -> Failure {
    Failure::new("postgres.in_use", "the PostgreSQL resource has blockers")
}

fn load(order: &VerifiedOrder, key: &Path) -> Result<(Input, Login), Failure> {
    let input: Input = database_run::input(order)?;
    validate_names(&[&input.database, &input.owner])?;
    let database = input.database.to_ascii_lowercase();
    let owner = input.owner.to_ascii_lowercase();
    if input.run.user != "postgres"
        || [
            "postgres",
            "mysql",
            "sys",
            "information_schema",
            "performance_schema",
        ]
        .contains(&database.as_str())
        || database.starts_with("template")
        || owner == "postgres"
        || owner == "default"
        || owner.starts_with("pg_")
    {
        return Err(invalid("protected PostgreSQL resource"));
    }
    let login = database_run::secret(order, key)?;
    Ok((input, login))
}

pub(crate) async fn cluster(client: &Client) -> Result<(String, i64), Failure> {
    let row = client.query_one(
        "SELECT system_identifier::text, (extract(epoch FROM pg_postmaster_start_time()) * 1000000)::bigint
         FROM pg_catalog.pg_control_system() WHERE NOT pg_catalog.pg_is_in_recovery()",
        &[],
    ).await.map_err(|_| stale())?;
    Ok((
        row.try_get(0).map_err(|_| stale())?,
        row.try_get(1).map_err(|_| stale())?,
    ))
}

pub(crate) async fn owner_oid(client: &Client, owner: &str) -> Result<Option<u32>, Failure> {
    let row = client
        .query_opt(
            "SELECT oid, oid >= 16384 AND rolcanlogin AND NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls)
             AND NOT EXISTS (SELECT FROM pg_auth_members WHERE roleid=pg_roles.oid OR member=pg_roles.oid)
             FROM pg_roles WHERE rolname=$1",
            &[&owner],
        )
        .await
        .map_err(|_| query_failed())?;
    row.map(|row| {
        if row.try_get(1).map_err(|_| stale())? {
            row.try_get(0).map_err(|_| stale())
        } else {
            Err(stale())
        }
    })
    .transpose()
}

pub(crate) async fn database_oid(
    client: &Client,
    database: &str,
    owner: u32,
) -> Result<Option<u32>, Failure> {
    let row = client
        .query_opt(
            "SELECT oid, oid >= 16384 AND datdba=$2 AND NOT datistemplate
             FROM pg_database WHERE datname=$1",
            &[&database, &owner],
        )
        .await
        .map_err(|_| query_failed())?;
    row.map(|row| {
        if row.try_get(1).map_err(|_| stale())? {
            row.try_get(0).map_err(|_| stale())
        } else {
            Err(stale())
        }
    })
    .transpose()
}

async fn present(client: &Client, resource: Resource, oid: u32) -> Result<bool, Failure> {
    let sql = match resource {
        Resource::Database => "SELECT EXISTS (SELECT FROM pg_database WHERE oid=$1)",
        Resource::Role => "SELECT EXISTS (SELECT FROM pg_roles WHERE oid=$1)",
    };
    client
        .query_one(sql, &[&oid])
        .await
        .map_err(|_| query_failed())?
        .try_get(0)
        .map_err(|_| query_failed())
}

async fn blockers(client: &Client, identity: &Identity, database: &str) -> Result<(), Failure> {
    let row = client
        .query_one(
            "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE datid=$1)
             OR EXISTS (SELECT FROM pg_replication_slots WHERE datoid=$1)
             OR EXISTS (SELECT FROM pg_prepared_xacts WHERE database=$3)
             OR EXISTS (SELECT FROM pg_subscription WHERE subdbid=$1)
             OR EXISTS (SELECT FROM pg_shdepend WHERE refclassid='pg_authid'::regclass
                 AND refobjid=$2 AND dbid<>$1 AND NOT
                 (dbid=0 AND classid='pg_database'::regclass AND objid=$1))",
            &[&identity.database_oid, &identity.role_oid, &database],
        )
        .await
        .map_err(|_| query_failed())?;
    if row.try_get(0).map_err(|_| query_failed())? {
        return Err(in_use());
    }
    Ok(())
}

pub(crate) async fn admin(run: &Run<'_>, password: &str) -> Result<Client, Failure> {
    let client = login_service(run, "postgres", "postgres", password).await?;
    check_login(&client, "postgres", "postgres").await?;
    client
        .batch_execute("SET search_path = pg_catalog, pg_temp; SET lock_timeout = '3s'")
        .await
        .map_err(|_| query_failed())?;
    Ok(client)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleRead {
    run: Target,
    role: String,
    #[serde(rename = "sealed")]
    _sealed: String,
}

pub(crate) fn validate_role(run: &Target, role: &str) -> Result<(), Failure> {
        validate_names(&[role])?;
        let normalized = role.to_ascii_lowercase();
        if run.user != "postgres"
            || normalized.starts_with("pg_")
            || matches!(
                normalized.as_str(),
                "postgres"
                    | "public"
                    | "none"
                    | "current_user"
                    | "session_user"
                    | "current_role"
                    | "system_user"
            )
        {
            return Err(invalid("protected PostgreSQL role"));
        }
        Ok(())
    }
/// Reads a named role and its cluster identity on the exact container run.
///
/// # Errors
///
/// The order, credential, container run or PostgreSQL cluster could not be verified.
pub fn postgres_role_read(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let input: RoleRead = database_run::input(order)?;
    validate_role(&input.run, &input.role)?;
    let credential: Login = database_run::secret(order, key)?;
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &credential.password).await?;
        let (system_id, epoch) = cluster(&client).await?;
        let row = client
            .query_opt(
                "SELECT oid FROM pg_catalog.pg_roles WHERE rolname=$1",
                &[&input.role],
            )
            .await
            .map_err(|_| query_failed())?;
        let role_oid: Option<u32> = row
            .map(|row| row.try_get(0).map_err(|_| query_failed()))
            .transpose()?;
        run.check()?;
        Ok(json!({
            "system_id": system_id,
            "epoch": epoch,
            "role_oid": role_oid,
        }))
    })
}

/// Attests a database and its dedicated login role, and checks server-side blockers.
///
/// # Errors
///
/// The exact run, live ownership, or absence of blockers could not be established.
pub fn postgres_database_guard(order: &VerifiedOrder, key: &Path) -> Result<Value, Failure> {
    let (input, credential) = load(order, key)?;
    if input.identity.is_some() || input.confirm_role_absence || input.fence_journal.is_some() {
        return Err(invalid("unexpected PostgreSQL identity"));
    }
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &credential.password).await?;
        let (system_id, epoch) = cluster(&client).await?;
        let role_oid = owner_oid(&client, &input.owner).await?.ok_or_else(stale)?;
        let database_oid = database_oid(&client, &input.database, role_oid)
            .await?
            .ok_or_else(stale)?;
        if let Some(binding) = input.create_binding.as_ref() {
            binding.validate()?;
            binding.cluster.as_ref().ok_or_else(stale)?.check(&client).await?;
            binding.owns_role(&client, &input.owner, role_oid).await?;
            if binding.database_oid != Some(database_oid) {
                return Err(stale());
            }
        }
        let identity = Identity {
            system_id,
            epoch,
            database_oid,
            role_oid,
        };
        if !input.fence_before_check {
            blockers(&client, &identity, &input.database).await?;
        }
        run.check()?;
        Ok(json!(identity))
    })
}

/// Drops one previously attested database using PostgreSQL's native non-forced drop.
///
/// # Errors
///
/// The named object changed, is in use, or its absence could not be verified.
pub fn postgres_database_drop(
    order: &VerifiedOrder,
    key: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    remove(order, key, note, Resource::Database)
}

/// Drops one previously attested login role with the role catalogue locked.
///
/// # Errors
///
/// The named role changed, has dependencies, or its absence could not be verified.
pub fn postgres_role_drop(
    order: &VerifiedOrder,
    key: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    remove(order, key, note, Resource::Role)
}

async fn database_name_exists(client: &Client, name: &str) -> Result<bool, Failure> {
    client.query_one("SELECT EXISTS (SELECT FROM pg_database WHERE datname=$1)", &[&name])
        .await.map_err(|_| query_failed())?.try_get(0).map_err(|_| query_failed())
}

fn remove_before_database(
    input: &Input,
    credential: &Login,
    binding: &CreateBinding,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    binding.validate()?;
    if binding.database_oid.is_some() || input.identity.is_some() || input.confirm_role_absence
        || input.fence_before_check || input.fence_journal.is_some()
    {
        return Err(invalid("unexpected PostgreSQL removal mode"));
    }
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &credential.password).await?;
        if let Some(cluster) = binding.cluster.as_ref() {
            cluster.check(&client).await?;
        }
        client.batch_execute("BEGIN; LOCK TABLE pg_authid, pg_database IN SHARE ROW EXCLUSIVE MODE")
            .await.map_err(|_| query_failed())?;
        if database_name_exists(&client, &input.database).await? {
            return Err(stale());
        }
        if let Some(oid) = owner_oid(&client, &input.owner).await? {
            binding.owns_role(&client, &input.owner, oid).await?;
            run.check()?;
            note(&json!(binding)).map_err(|_| Failure::new(
                "postgres.record_failed", "the drop intent could not be journaled"))?;
            run.check()?;
            client
                .simple_query(&format!(r#"DROP ROLE "{}""#, input.owner))
                .await
                .map_err(|error| drop_error(&error))?;
        }
        if let Some(oid) = binding.role_oid {
            if present(&client, Resource::Role, oid).await? {
                return Err(stale());
            }
        }
        if owner_oid(&client, &input.owner).await?.is_some() {
            return Err(stale());
        }
        crate::postgres_create::commit(&client, &run).await?;
        Ok(json!({"absent":true,"create_binding":binding}))
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
fn remove(
    order: &VerifiedOrder,
    key: &Path,
    note: &dyn Fn(&Value) -> Result<(), String>,
    resource: Resource,
) -> Result<Value, Failure> {
    let (input, credential) = load(order, key)?;
    if let Some(binding) = input.create_binding.as_ref() {
        if resource != Resource::Role {
            return Err(invalid("unexpected PostgreSQL creation binding"));
        }
        return remove_before_database(&input, &credential, binding, note);
    }
    let fence = match (
        resource,
        input.fence_journal.as_ref(),
        input.confirm_role_absence,
    ) {
        (Resource::Database, Some(journal), false) => {
            validate_names(&[&journal.schema, &journal.table])?;
            let schema = journal.schema.to_ascii_lowercase();
            if schema.starts_with("pg_") || schema == "information_schema" || schema == "public" {
                return Err(invalid("protected PostgreSQL schema"));
            }
            Some(journal)
        }
        (Resource::Role, None, _) => None,
        _ => return Err(invalid("unexpected PostgreSQL removal mode")),
    };
    if input.fence_before_check {
        return Err(invalid("unexpected PostgreSQL removal mode"));
    }
    let identity = input.identity.as_ref().ok_or_else(stale)?;
    let journal = json!(identity);
    let recovery = order.is_recovered() && order.note() == Some(&journal);
    if identity.database_oid < 16384 || identity.role_oid < 16384 {
        return Err(stale());
    }
    let run = Run::attach(&input.run)?;
    within(run.deadline, async {
        let client = admin(&run, &credential.password).await?;
        if cluster(&client).await? != (identity.system_id.clone(), identity.epoch) {
            return Err(stale());
        }

        let oid = match resource {
            Resource::Database => {
                if owner_oid(&client, &input.owner).await? != Some(identity.role_oid) {
                    return Err(stale());
                }
                identity.database_oid
            }
            Resource::Role => {
                client
                    .batch_execute("BEGIN; LOCK TABLE pg_authid IN SHARE ROW EXCLUSIVE MODE")
                    .await
                    .map_err(|_| query_failed())?;
                if database_oid(&client, &input.database, identity.role_oid)
                    .await?
                    .is_some()
                    || present(&client, Resource::Database, identity.database_oid).await?
                {
                    return Err(stale());
                }
                identity.role_oid
            }
        };
        let observed = match resource {
            Resource::Database => database_oid(&client, &input.database, identity.role_oid).await?,
            Resource::Role => owner_oid(&client, &input.owner).await?,
        };
        if observed == Some(oid) {
            run.check()?;
            note(&journal).map_err(|_| {
                Failure::new(
                    "postgres.record_failed",
                    "the drop intent could not be journaled",
                )
            })?;
            run.check()?;
            if let Some(fence) = fence {
                drop_fenced(&client, &run, &input, identity, fence).await?;
            } else {
                let sql = format!(r#"DROP ROLE "{}""#, input.owner);
                client
                    .simple_query(&sql)
                    .await
                    .map_err(|error| drop_error(&error))?;
            }
        } else if observed.is_some() || !(recovery || input.confirm_role_absence) {
            return Err(stale());
        }
        let replacement = match resource {
            Resource::Database => database_oid(&client, &input.database, identity.role_oid).await?,
            Resource::Role => owner_oid(&client, &input.owner).await?,
        };
        if replacement.is_some() || present(&client, resource, oid).await? {
            return Err(Failure::new(
                "postgres.drop_incomplete",
                "the PostgreSQL object still exists",
            ));
        }
        match fence {
            Some(fence) => {
                restore_fence(&client, &input.database, identity.database_oid, fence).await?;
            }
            None => {
                client
                    .batch_execute("COMMIT")
                    .await
                    .map_err(|_| query_failed())?;
            }
        }
        run.check()?;
        Ok(json!({"absent": true, "identity": identity}))
    })
}

fn drop_error(error: &tokio_postgres::Error) -> Failure {
    match error.code() {
        Some(&SqlState::OBJECT_IN_USE | &SqlState::DEPENDENT_OBJECTS_STILL_EXIST) => in_use(),
        _ => query_failed(),
    }
}

async fn drop_fenced(
    client: &Client,
    run: &Run<'_>,
    input: &Input,
    identity: &Identity,
    fence: &Journal,
) -> Result<(), Failure> {
    client.batch_execute("SET statement_timeout = '4s'; BEGIN; LOCK TABLE pg_database IN SHARE ROW EXCLUSIVE MODE")
        .await.map_err(|_| query_failed())?;
    if database_oid(client, &input.database, identity.role_oid).await?
        != Some(identity.database_oid)
    {
        return Err(stale());
    }
    // Use the stock restore journal, keyed to the attested database OID and its original setting.
    let table = fence.relation();
    client
        .batch_execute(&format!(
            r#"CREATE SCHEMA IF NOT EXISTS "{}";
             CREATE TABLE IF NOT EXISTS {table}
             (oid oid PRIMARY KEY, datname name NOT NULL, allow_connections boolean NOT NULL)"#,
            fence.schema
        ))
        .await
        .map_err(|_| query_failed())?;
    client
        .execute(
            &format!(
                "INSERT INTO {table} SELECT oid,datname,datallowconn FROM pg_database
         WHERE oid=$1 AND datname=$2 ON CONFLICT (oid) DO NOTHING"
            ),
            &[&identity.database_oid, &input.database],
        )
        .await
        .map_err(|_| query_failed())?;
    client
        .batch_execute(&format!(
            r#"ALTER DATABASE "{}" ALLOW_CONNECTIONS false; COMMIT"#,
            input.database
        ))
        .await
        .map_err(|_| query_failed())?;

    let result = async {
        blockers(client, identity, &input.database).await?;
        if database_oid(client, &input.database, identity.role_oid).await?
            != Some(identity.database_oid)
        {
            return Err(stale());
        }
        run.check()?;
        // DROP DATABASE is one top-level statement and PostgreSQL independently refuses active sessions.
        let sql = format!(r#"DROP DATABASE "{}""#, input.database);
        client
            .simple_query(&sql)
            .await
            .map_err(|error| drop_error(&error))?;
        Ok(())
    }
    .await;
    if result.is_err() {
        restore_fence(client, &input.database, identity.database_oid, fence).await?;
    }
    result
}

async fn restore_fence(
    client: &Client,
    database: &str,
    oid: u32,
    fence: &Journal,
) -> Result<(), Failure> {
    let table = fence.relation();
    client
        .batch_execute("BEGIN; LOCK TABLE pg_database IN SHARE ROW EXCLUSIVE MODE")
        .await
        .map_err(|_| query_failed())?;
    let has_journal: bool = client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
        .await
        .map_err(|_| query_failed())?
        .get(0);
    if has_journal {
        let prior = client
            .query_opt(
                &format!(
                    "SELECT format('ALTER DATABASE %I ALLOW_CONNECTIONS %s', d.datname,
                                   CASE WHEN j.allow_connections THEN 'true' ELSE 'false' END)
             FROM {table} j JOIN pg_database d ON d.oid=j.oid
             WHERE j.oid=$1 AND j.datname=$2"
                ),
                &[&oid, &database],
            )
            .await
            .map_err(|_| query_failed())?;
        if let Some(prior) = prior {
            let restore: String = prior.get(0);
            client
                .batch_execute(&restore)
                .await
                .map_err(|_| query_failed())?;
        }
        client
            .execute(
                &format!("DELETE FROM {table} WHERE oid=$1 AND datname=$2"),
                &[&oid, &database],
            )
            .await
            .map_err(|_| query_failed())?;
    }
    client
        .batch_execute("COMMIT")
        .await
        .map_err(|_| query_failed())?;
    Ok(())
}

#[cfg(test)]
mod role_read_tests {
    use serde_json::json;

    use super::{validate_role, RoleRead};

    #[test]
    fn preflight_accepts_only_named_non_system_roles_with_the_admin_login() {
        for (role, login, allowed) in [
            ("Reader_1", "postgres", true),
            ("Reader_1", "reader", false),
            ("PG_Read_All_Data", "postgres", false),
            ("postgres", "postgres", false),
            ("CURRENT_USER", "postgres", false),
            ("x y", "postgres", false),
        ] {
            let input: RoleRead = serde_json::from_value(json!({
                "run": {"id": "0".repeat(64), "started_at": "fixture", "port": 5432, "user": login},
                "role": role,
                "sealed": ""
            }))
            .expect("role read input");
            assert_eq!(validate_role(&input.run, &input.role).is_ok(), allowed, "{role} as {login}");
        }
    }
}
