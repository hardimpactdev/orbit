//! `database.destroy`: removes one database connection's database and logins from the node's PostgreSQL server, and
//! only what Orbit provably made (Orbit's `sql_destroy.rs`: `database_removal_read` and `database_removal_drop`),
//! through sqlx.
//!
//! The read classifies every name before anything changes. The owner login is Orbit's only when it carries the
//! connection's create tag (the attempt the create put on it as the role's comment) and holds no elevated attribute.
//! A recorded extra login is Orbit's when it is plain, with REPLICATION only when its record says so. The database is
//! Orbit's only when that owner holds it. Anything else is foreign and is never dropped: a connection whose create
//! succeeded (`strict`) refuses the removal with `database.ownership_unproven`; one whose create failed keeps the
//! foreign names on the server, and its record goes.
//!
//! The drop is bound to the OIDs the read saw. The database is closed to new sessions first; then, with no new
//! session able to arrive, the blockers are checked again, and only then does anything get dropped. The database goes
//! with everything in it, then the logins. Any failure gives the database its original `ALLOW_CONNECTIONS` back.

use std::collections::HashMap;

use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection as _, MySqlConnection, PgConnection};

use super::super::roles::database::Driver;
use super::{
    ADMIN_TIMEOUT, Context, attempt_tag, mysql, name_param_max, privilege, session, valid_name_max,
};

/// Parameterized catalog read of the plan's roles (oid, Orbit's privilege rule, replication, attempt tag).
pub(super) const ROLES_READ_SQL: &str = concat!(
    "SELECT r.rolname::text, r.oid::bigint, ",
    privilege::pg_elevated!(),
    ", r.rolreplication, \
     coalesce(shobj_description(r.oid, 'pg_authid') = $2::text, false) \
     FROM pg_catalog.pg_authid r WHERE r.rolname::text = ANY($1)"
);

/// Parameterized catalog read of the plan's databases (name, oid, owner oid, allow_connections).
pub(super) const DATABASE_READ_SQL: &str = "SELECT datname::text, oid::bigint, datdba::bigint, datallowconn \
     FROM pg_catalog.pg_database WHERE datname::text = ANY($1)";

/// Parameterized blocker count for a database: sessions, replication slots, prepared transactions and subscriptions.
pub(super) const DB_BLOCKERS_SQL: &str = "SELECT count(*) FROM (\
     SELECT 1 FROM pg_catalog.pg_stat_activity WHERE datid::bigint = $1 AND pid <> pg_backend_pid() \
     UNION ALL SELECT 1 FROM pg_catalog.pg_replication_slots WHERE datoid::bigint = $1 \
     UNION ALL SELECT 1 FROM pg_catalog.pg_prepared_xacts WHERE database = $2::name \
     UNION ALL SELECT 1 FROM pg_catalog.pg_subscription WHERE subdbid::bigint = $1\
     ) blockers";

/// Parameterized blocker count for roles outside the databases being dropped (what the logins own or are granted inside
/// the dropped databases goes with them, and so do the databases themselves).
pub(super) const ROLE_BLOCKERS_OUTSIDE_DB_SQL: &str = "SELECT count(*) FROM pg_catalog.pg_shdepend dep \
     WHERE dep.refclassid = 'pg_catalog.pg_authid'::regclass \
       AND dep.refobjid::bigint = ANY($1) \
       AND NOT (dep.dbid::bigint = ANY($2)) \
       AND NOT (dep.dbid = 0 AND dep.classid = 'pg_catalog.pg_database'::regclass AND dep.objid::bigint = ANY($2))";

/// Parameterized blocker count for roles when no database is being dropped.
pub(super) const ROLE_BLOCKERS_ALL_SQL: &str = "SELECT count(*) FROM pg_catalog.pg_shdepend dep \
     WHERE dep.refclassid = 'pg_catalog.pg_authid'::regclass \
       AND dep.refobjid::bigint = ANY($1)";

/// Parameterized check that a database still matches the OID, name and owner the read saw.
pub(super) const VERIFY_DB_OID_SQL: &str = "SELECT EXISTS (\
     SELECT 1 FROM pg_catalog.pg_database WHERE oid::bigint = $1 AND datname = $2::name AND datdba::bigint = $3)";

/// Parameterized check that a role name has not been replaced with another OID since the read.
pub(super) const VERIFY_ROLE_STALE_SQL: &str = "SELECT EXISTS (\
     SELECT 1 FROM pg_catalog.pg_authid WHERE rolname = $1::name AND oid::bigint <> $2)";

/// Parameterized check that a fenced database still exists under the same OID and name before restoring it.
const VERIFY_DB_EXISTS_FOR_RESTORE_SQL: &str = "SELECT EXISTS (\
     SELECT 1 FROM pg_catalog.pg_database WHERE oid::bigint = $1 AND datname = $2::name)";

/// Parameterized verification that neither any dropped database OID nor any dropped role OID remains.
const REMAINING_SQL: &str = "SELECT (SELECT count(*) FROM pg_catalog.pg_database WHERE oid::bigint = ANY($1)) \
     + (SELECT count(*) FROM pg_catalog.pg_authid WHERE oid::bigint = ANY($2))";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Absent,
    Own,
    Foreign,
}

/// A login as the server holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Role {
    oid: i64,
    /// SUPERUSER, CREATEDB, CREATEROLE, BYPASSRLS or any role membership (`privilege`).
    elevated: bool,
    replication: bool,
    /// Its comment is the connection's create attempt.
    tagged: bool,
}

/// A database as the server holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Held {
    pub(super) oid: i64,
    owner: i64,
    allow_connections: bool,
}

/// What the Gateway asks to remove.
#[derive(Debug)]
pub(super) struct Plan<'a> {
    pub(super) database: &'a str,
    /// All databases belonging to this connection: primary plus any recorded test pool members.
    pub(super) databases: Vec<&'a str>,
    pub(super) owner: &'a str,
    /// Whether the owner role itself should be dropped (false when shared by another connection of the same Instance).
    pub(super) drop_owner: bool,
    /// Whether an existing plain owner is accepted regardless of attempt tag (shared Instance owner).
    pub(super) adopt_owner: bool,
    /// MySQL test prefix grant to revoke when the owner stays.
    pub(super) test_prefix: Option<&'a str>,
    /// The recorded extra logins and whether each record holds REPLICATION.
    pub(super) users: Vec<(&'a str, bool)>,
    /// The connection's create attempt; a connection with none has no provable owner.
    pub(super) attempt: Option<&'a str>,
    /// The create succeeded: a foreign name refuses the removal instead of staying.
    pub(super) strict: bool,
}

fn reserved(driver: Driver, name: &str) -> bool {
    match driver {
        Driver::Pgsql => name == "postgres" || name.starts_with("pg_"),
        Driver::Mysql => mysql::reserved_user(name),
        Driver::Redis => name == "default",
    }
}

impl<'a> Plan<'a> {
    pub(super) fn from_params(driver: Driver, params: &'a Value) -> Result<Self, String> {
        let db_max = driver.database_name_max();
        let login_max = driver.login_name_max();
        let database = name_param_max(params, "database", db_max)?;
        let databases = match &params["databases"] {
            Value::Null => vec![database],
            Value::Array(items) => {
                if items.is_empty() || items.len() > 34 {
                    return Err("params.databases must hold 1 to 34 database names".into());
                }
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let name = item
                        .as_str()
                        .filter(|n| valid_name_max(n, db_max))
                        .ok_or("params.databases holds an invalid database name")?;
                    if !out.contains(&name) {
                        out.push(name);
                    }
                }
                if !out.contains(&database) {
                    return Err("params.databases must include params.database".into());
                }
                out
            }
            _ => return Err("params.databases must be a list".into()),
        };
        let owner = name_param_max(params, "owner", login_max)?;
        let drop_owner = match &params["drop_owner"] {
            Value::Null => true,
            Value::Bool(b) => *b,
            _ => return Err("params.drop_owner must be a boolean".into()),
        };
        let adopt_owner = match &params["adopt_owner"] {
            Value::Null => false,
            Value::Bool(b) => *b,
            _ => return Err("params.adopt_owner must be a boolean".into()),
        };
        let test_prefix = match &params["test_prefix"] {
            Value::Null => None,
            Value::String(p) if valid_name_max(p, db_max) => Some(p.as_str()),
            _ => return Err("params.test_prefix is invalid".into()),
        };
        let users = params["users"]
            .as_array()
            .ok_or("params.users must be a list")?
            .iter()
            .map(|u| {
                let name = u["name"]
                    .as_str()
                    .filter(|n| valid_name_max(n, login_max) && !reserved(driver, n) && *n != owner)
                    .ok_or("params.users holds an invalid name")?;
                let replication = u["replication"]
                    .as_bool()
                    .ok_or("params.users holds a user without replication")?;
                Ok((name, replication))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if reserved(driver, owner) {
            return Err("params.owner is a system role".into());
        }
        let attempt = match &params["attempt"] {
            Value::Null => None,
            Value::String(a) if attempt_tag(a) => Some(a.as_str()),
            _ => return Err("params.attempt must be 32 lower-case hex digits".into()),
        };
        let strict = params["strict"]
            .as_bool()
            .ok_or("params.strict must be a boolean")?;
        Ok(Self {
            database,
            databases,
            owner,
            drop_owner,
            adopt_owner,
            test_prefix,
            users,
            attempt,
            strict,
        })
    }

    fn logins(&self) -> impl Iterator<Item = &'a str> + '_ {
        std::iter::once(self.owner).chain(self.users.iter().map(|(u, _)| *u))
    }
}

/// What the server holds under the plan's names.
#[derive(Debug, Default)]
pub(super) struct Found {
    roles: HashMap<String, Role>,
    databases: HashMap<String, Held>,
}

/// Every name of the plan, classified.
#[derive(Debug)]
pub(super) struct Classified<'a> {
    owner: (State, Option<i64>),
    users: Vec<(&'a str, State, Option<i64>)>,
    databases: Vec<(&'a str, State, Option<Held>)>,
}

fn classify<'a>(plan: &Plan<'a>, found: &Found) -> Classified<'a> {
    let state = |role: Option<&Role>, own: &dyn Fn(&Role) -> bool| match role {
        None => State::Absent,
        Some(r) if !r.elevated && own(r) => State::Own,
        Some(_) => State::Foreign,
    };
    let owner_role = found.roles.get(plan.owner);
    let owner = state(owner_role, &|r| {
        (plan.adopt_owner || r.tagged) && !r.replication
    });
    let users = plan
        .users
        .iter()
        .map(|(name, replication)| {
            let role = found.roles.get(*name);
            let s = state(role, &|r| *replication || !r.replication);
            (*name, s, role.map(|r| r.oid))
        })
        .collect();
    let databases = plan
        .databases
        .iter()
        .map(|name| match found.databases.get(*name).copied() {
            None => (*name, State::Absent, None),
            Some(held) => {
                let own = owner == State::Own && owner_role.map(|r| r.oid) == Some(held.owner);
                (
                    *name,
                    if own { State::Own } else { State::Foreign },
                    Some(held),
                )
            }
        })
        .collect();
    Classified {
        owner: (owner, owner_role.map(|r| r.oid)),
        users,
        databases,
    }
}

impl<'a> Classified<'a> {
    fn foreign(&self, plan: &Plan<'a>) -> Vec<&'a str> {
        let mut names = Vec::new();
        if self.owner.0 == State::Foreign {
            names.push(plan.owner);
        }
        names.extend(
            self.users
                .iter()
                .filter(|(_, s, _)| *s == State::Foreign)
                .map(|(n, ..)| *n),
        );
        names.extend(
            self.databases
                .iter()
                .filter(|(_, s, _)| *s == State::Foreign)
                .map(|(n, ..)| *n),
        );
        names
    }

    fn own_databases(&self) -> Vec<(&'a str, Held)> {
        self.databases
            .iter()
            .filter_map(|(name, s, held)| (*s == State::Own).then_some((*name, (*held)?)))
            .collect()
    }

    #[cfg(test)]
    fn own_database(&self) -> Option<Held> {
        self.own_databases().first().map(|(_, h)| *h)
    }

    /// The logins to drop, extra users first, each bound to its OID.
    fn own_roles(&self, plan: &Plan<'a>) -> Vec<(&'a str, i64)> {
        let mut roles: Vec<_> = self
            .users
            .iter()
            .filter_map(|(n, s, oid)| (*s == State::Own).then_some((*n, (*oid)?)))
            .collect();
        if plan.drop_owner
            && let (State::Own, Some(oid)) = self.owner
        {
            roles.push((plan.owner, oid));
        }
        roles
    }
}

pub(super) fn fence_database_sql(name: &str) -> String {
    format!("ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS false")
}

pub(super) fn restore_database_sql(name: &str, allow_connections: bool) -> String {
    format!("ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS {allow_connections}")
}

pub(super) fn drop_database_sql(name: &str) -> String {
    format!("DROP DATABASE \"{name}\"")
}

pub(super) fn drop_role_sql(name: &str) -> String {
    format!("DROP ROLE IF EXISTS \"{name}\"")
}

fn in_use(database: &str) -> String {
    format!(
        "database.in_use: sessions, replication, subscriptions or other databases still use {database} or its logins"
    )
}

fn stale(database: &str) -> String {
    format!("database.stale: a name changed on the server while {database} was removed")
}

fn drop_sqlx_error(database: &str, error: &sqlx::Error) -> String {
    if session::in_use_error(error) {
        in_use(database)
    } else {
        "database.query_failed: the database drop failed".to_owned()
    }
}

async fn read_found(conn: &mut PgConnection, plan: &Plan<'_>) -> Result<Found, String> {
    let names: Vec<String> = plan.logins().map(str::to_owned).collect();
    let role_rows: Vec<(String, i64, bool, bool, bool)> = sqlx::query_as(ROLES_READ_SQL)
        .bind(&names)
        .bind(plan.attempt)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to read role catalog".to_owned())?;
    let mut found = Found::default();
    for (name, oid, elevated, replication, tagged) in role_rows {
        found.roles.insert(
            name,
            Role {
                oid,
                elevated,
                replication,
                tagged,
            },
        );
    }
    let db_names: Vec<String> = plan.databases.iter().map(|s| (*s).to_owned()).collect();
    let db_rows: Vec<(String, i64, i64, bool)> = sqlx::query_as(DATABASE_READ_SQL)
        .bind(&db_names)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to read database catalog".to_owned())?;
    for (name, oid, owner, allow_connections) in db_rows {
        found.databases.insert(
            name,
            Held {
                oid,
                owner,
                allow_connections,
            },
        );
    }
    Ok(found)
}

async fn blockers_count(
    conn: &mut PgConnection,
    databases: &[(&str, i64)],
    roles: &[(&str, i64)],
) -> Result<i64, String> {
    let mut total = 0_i64;
    for (name, oid) in databases {
        let count: i64 = sqlx::query_scalar(DB_BLOCKERS_SQL)
            .bind(*oid)
            .bind(*name)
            .fetch_one(&mut *conn)
            .await
            .map_err(|_| "database.query_failed: failed to count database blockers".to_owned())?;
        total += count;
    }
    if !roles.is_empty() {
        let role_oids: Vec<i64> = roles.iter().map(|(_, oid)| *oid).collect();
        let count: i64 = if !databases.is_empty() {
            let db_oids: Vec<i64> = databases.iter().map(|(_, oid)| *oid).collect();
            sqlx::query_scalar(ROLE_BLOCKERS_OUTSIDE_DB_SQL)
                .bind(&role_oids)
                .bind(&db_oids)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| "database.query_failed: failed to count role blockers".to_owned())?
        } else {
            sqlx::query_scalar(ROLE_BLOCKERS_ALL_SQL)
                .bind(&role_oids)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| "database.query_failed: failed to count role blockers".to_owned())?
        };
        total += count;
    }
    Ok(total)
}

async fn restore_databases(
    _ctx: &Context,
    admin: &session::Admin,
    fenced: &[(&str, Held)],
) -> Result<(), String> {
    if fenced.is_empty() {
        return Ok(());
    }
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let res = async {
        for &(name, held) in fenced {
            let exists: bool = sqlx::query_scalar(VERIFY_DB_EXISTS_FOR_RESTORE_SQL)
                .bind(held.oid)
                .bind(name)
                .fetch_one(&mut conn)
                .await
                .map_err(|_| {
                    "database.query_failed: failed to verify database for restore".to_owned()
                })?;
            if exists {
                sqlx::raw_sql(AssertSqlSafe(restore_database_sql(
                    name,
                    held.allow_connections,
                )))
                .execute(&mut conn)
                .await
                .map_err(|_| {
                    "database.query_failed: failed to restore ALLOW_CONNECTIONS".to_owned()
                })?;
            }
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    res
}

/// What a removal drops, each name bound to the OID the read saw, and the foreign names that stay.
#[derive(Debug)]
pub(super) struct Removal<'a> {
    name: &'a str,
    databases: Vec<(&'a str, Held)>,
    roles: Vec<(&'a str, i64)>,
    kept: Vec<&'a str>,
}

/// Reads and classifies every name of the plan. A strict plan with a foreign name is `database.ownership_unproven`.
pub(super) fn prepare<'a>(
    _ctx: &Context,
    admin: &session::Admin,
    plan: &Plan<'a>,
) -> Result<Removal<'a>, String> {
    let found = session::block_on(async {
        let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
        let found = read_found(&mut conn, plan).await;
        let _ = conn.close().await;
        found
    })??;
    let classified = classify(plan, &found);
    let kept = classified.foreign(plan);
    if plan.strict && !kept.is_empty() {
        return Err(format!(
            "database.ownership_unproven: Orbit cannot prove it made {} on the server",
            kept.join(", ")
        ));
    }
    Ok(Removal {
        name: plan.database,
        databases: classified.own_databases(),
        roles: classified.own_roles(plan),
        kept,
    })
}

impl Removal<'_> {
    fn bound_databases(&self) -> Vec<(&str, i64)> {
        self.databases.iter().map(|(n, h)| (*n, h.oid)).collect()
    }

    /// Refuses while anything uses what would go; nothing has changed yet.
    pub(super) fn check(&self, _ctx: &Context, admin: &session::Admin) -> Result<(), String> {
        if self.databases.is_empty() && self.roles.is_empty() {
            return Ok(());
        }
        let bound = self.bound_databases();
        let blockers = session::block_on(async {
            let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
            let count = blockers_count(&mut conn, &bound, &self.roles).await;
            let _ = conn.close().await;
            count
        })??;
        if blockers != 0 {
            return Err(in_use(self.name));
        }
        Ok(())
    }

    /// Runs the drop; on failure, restores `ALLOW_CONNECTIONS` on every fenced database that survived.
    /// Then proves each dropped OID is gone.
    pub(super) fn run(&self, ctx: &Context, admin: &session::Admin) -> Result<(), String> {
        if self.databases.is_empty() && self.roles.is_empty() {
            return Ok(());
        }
        let bound = self.bound_databases();
        session::block_on(async {
            let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
            let mut fenced: Vec<(&str, Held)> = Vec::new();
            let outcome = async {
                for &(name, held) in &self.databases {
                    let matches: bool = sqlx::query_scalar(VERIFY_DB_OID_SQL)
                        .bind(held.oid)
                        .bind(name)
                        .bind(held.owner)
                        .fetch_one(&mut conn)
                        .await
                        .map_err(|_| {
                            "database.query_failed: failed to verify database OID".to_owned()
                        })?;
                    if !matches {
                        return Err(stale(name));
                    }
                    sqlx::raw_sql(AssertSqlSafe(fence_database_sql(name)))
                        .execute(&mut conn)
                        .await
                        .map_err(|_| {
                            "database.query_failed: failed to fence database".to_owned()
                        })?;
                    fenced.push((name, held));
                }
                if !self.databases.is_empty()
                    && blockers_count(&mut conn, &bound, &self.roles).await? != 0
                {
                    return Err(in_use(self.name));
                }
                for &(name, _) in &self.databases {
                    sqlx::raw_sql(AssertSqlSafe(drop_database_sql(name)))
                        .execute(&mut conn)
                        .await
                        .map_err(|err| drop_sqlx_error(name, &err))?;
                    fenced.retain(|(f, _)| *f != name);
                }
                for (role_name, role_oid) in &self.roles {
                    let changed: bool = sqlx::query_scalar(VERIFY_ROLE_STALE_SQL)
                        .bind(*role_name)
                        .bind(*role_oid)
                        .fetch_one(&mut conn)
                        .await
                        .map_err(|_| {
                            "database.query_failed: failed to verify role OID".to_owned()
                        })?;
                    if changed {
                        return Err(stale(self.name));
                    }
                    sqlx::raw_sql(AssertSqlSafe(drop_role_sql(role_name)))
                        .execute(&mut conn)
                        .await
                        .map_err(|err| drop_sqlx_error(self.name, &err))?;
                }
                let db_oids: Vec<i64> = self.databases.iter().map(|(_, h)| h.oid).collect();
                let role_oids: Vec<i64> = self.roles.iter().map(|(_, oid)| *oid).collect();
                let left: i64 = sqlx::query_scalar(REMAINING_SQL)
                    .bind(&db_oids)
                    .bind(&role_oids)
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|_| {
                        "database.query_failed: failed to verify removed objects".to_owned()
                    })?;
                if left != 0 {
                    return Err(format!(
                        "database.destroy_incomplete: {} or its logins are still there",
                        self.name
                    ));
                }
                Ok::<_, String>(())
            }
            .await;
            let _ = conn.close().await;
            if let Err(error) = outcome {
                if !fenced.is_empty()
                    && let Err(restore_err) = restore_databases(ctx, admin, &fenced).await
                {
                    return Err(format!(
                        "{error}; restoring ALLOW_CONNECTIONS failed too: {restore_err}"
                    ));
                }
                return Err(error);
            }
            Ok(())
        })?
    }
}

/// What MySQL holds under one user account (Orbit's `sql_destroy.rs::Account`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MyAccount {
    elevated: bool,
    replication: bool,
    elsewhere: bool,
    tagged: bool,
}

async fn my_read_account(
    conn: &mut MySqlConnection,
    name: &str,
    attempt: Option<&str>,
) -> Result<Option<MyAccount>, String> {
    let elsewhere = mysql::user_elsewhere(conn, name).await?;
    let row: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(Repl_slave_priv = 'Y' AS SIGNED) FROM mysql.user WHERE User = ? AND Host = '%'",
    )
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to inspect MySQL account".to_owned())?;
    let Some(replication) = row else {
        return Ok(None);
    };
    let elevated = privilege::my_elevated(conn, name).await?;
    let tag: Option<String> = sqlx::query_scalar(
        "SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.attempt')) \
         FROM information_schema.USER_ATTRIBUTES WHERE USER = ? AND HOST = '%'",
    )
    .bind(name)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to inspect MySQL account attributes".to_owned())?
    .flatten();
    Ok(Some(MyAccount {
        elevated,
        replication: replication == 1,
        elsewhere,
        tagged: attempt.is_some() && tag.as_deref() == attempt,
    }))
}

fn my_classify_owner(account: Option<&MyAccount>, adopt_owner: bool) -> State {
    match account {
        None => State::Absent,
        Some(a) if !a.elevated && !a.elsewhere && !a.replication && (adopt_owner || a.tagged) => {
            State::Own
        }
        Some(_) => State::Foreign,
    }
}

fn my_classify_extra(account: Option<&MyAccount>) -> State {
    match account {
        None => State::Absent,
        Some(a) if !a.elevated && !a.elsewhere && !a.replication => State::Own,
        Some(_) => State::Foreign,
    }
}

/// A list of validated SQL identifiers as quoted string literals (ported from Orbit
/// `sql_destroy.rs:348-350`).
fn mysql_literals<'a>(names: impl IntoIterator<Item = std::borrow::Cow<'a, str>>) -> String {
    names
        .into_iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// MySQL's blocker query over validated identifiers; empty when there is nothing to check.
/// Ported from Orbit `apps/agent/crates/host/src/sql_destroy.rs:353-395`:
/// - `information_schema.PROCESSLIST` sessions on any dropped schema or by any dropped user;
/// - `performance_schema.metadata_locks` held by another thread on any dropped schema;
/// - `information_schema.KEY_COLUMN_USAGE` foreign keys outside the dropped schemas;
/// - `information_schema.{VIEWS,ROUTINES,TRIGGERS,EVENTS}` outside the dropped schemas whose
///   `DEFINER` is any dropped user (`<user>@%`).
pub(super) fn mysql_blockers_sql(databases: &[&str], users: &[&str]) -> String {
    use std::borrow::Cow;

    let mut parts = Vec::new();
    let names = mysql_literals(databases.iter().copied().map(Cow::Borrowed));
    let outside = |column: &str| {
        if databases.is_empty() {
            String::new()
        } else {
            format!(" AND {column} NOT IN ({names})")
        }
    };
    if !databases.is_empty() {
        parts.push(format!(
            "SELECT 1 FROM information_schema.PROCESSLIST WHERE DB IN ({names}) AND ID <> CONNECTION_ID()"
        ));
        parts.push(format!(
            "SELECT 1 FROM performance_schema.metadata_locks locks \
             LEFT JOIN performance_schema.threads threads ON threads.THREAD_ID = locks.OWNER_THREAD_ID \
             WHERE locks.OBJECT_SCHEMA IN ({names}) \
             AND (threads.PROCESSLIST_ID IS NULL OR threads.PROCESSLIST_ID <> CONNECTION_ID())"
        ));
        parts.push(format!(
            "SELECT 1 FROM information_schema.KEY_COLUMN_USAGE \
             WHERE REFERENCED_TABLE_SCHEMA IN ({names}){}",
            outside("TABLE_SCHEMA")
        ));
    }
    if !users.is_empty() {
        let user_names = mysql_literals(users.iter().copied().map(Cow::Borrowed));
        parts.push(format!(
            "SELECT 1 FROM information_schema.PROCESSLIST WHERE USER IN ({user_names}) AND ID <> CONNECTION_ID()"
        ));
        let definers = mysql_literals(users.iter().map(|user| Cow::Owned(format!("{user}@%"))));
        for (table, schema) in [
            ("VIEWS", "TABLE_SCHEMA"),
            ("ROUTINES", "ROUTINE_SCHEMA"),
            ("TRIGGERS", "TRIGGER_SCHEMA"),
            ("EVENTS", "EVENT_SCHEMA"),
        ] {
            parts.push(format!(
                "SELECT 1 FROM information_schema.{table} WHERE DEFINER IN ({definers}){}",
                outside(schema)
            ));
        }
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(
        "SELECT COUNT(*) FROM ({}) blockers",
        parts.join(" UNION ALL ")
    )
}

async fn my_blocked(
    conn: &mut MySqlConnection,
    databases: &[&str],
    users: &[&str],
) -> Result<bool, String> {
    let sql = mysql_blockers_sql(databases, users);
    if sql.is_empty() {
        return Ok(false);
    }
    let count: i64 = sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_one(conn)
        .await
        .map_err(|_| {
            "database.query_failed: failed to inspect MySQL destroy blockers".to_owned()
        })?;
    Ok(count > 0)
}

async fn mysql_destroy_async(admin: &session::Admin, plan: &Plan<'_>) -> Result<Value, String> {
    let mut conn = admin.my_connect("mysql").await?;
    let outcome = async {
        // Phase 1: classify owner, extra users and every planned database.
        let owner_acc = my_read_account(&mut conn, plan.owner, plan.attempt).await?;
        let owner_state = my_classify_owner(owner_acc.as_ref(), plan.adopt_owner);
        let mut user_states = Vec::with_capacity(plan.users.len());
        for (name, _) in &plan.users {
            let acc = my_read_account(&mut conn, name, plan.attempt).await?;
            user_states.push((*name, my_classify_extra(acc.as_ref())));
        }
        let mut db_states = Vec::with_capacity(plan.databases.len());
        for &db in &plan.databases {
            let s = if !mysql::schema_exists(&mut conn, db).await? {
                State::Absent
            } else if owner_state == State::Own
                && mysql::database_granted(&mut conn, plan.owner, db).await?
            {
                State::Own
            } else {
                State::Foreign
            };
            db_states.push((db, s));
        }

        let mut kept = Vec::new();
        if owner_state == State::Foreign {
            kept.push(plan.owner);
        }
        for (name, state) in &user_states {
            if *state == State::Foreign {
                kept.push(*name);
            }
        }
        for (db, state) in &db_states {
            if *state == State::Foreign {
                kept.push(*db);
            }
        }
        if plan.strict && !kept.is_empty() {
            return Err(format!(
                "database.ownership_unproven: Orbit cannot prove it made {} on the server",
                kept.join(", ")
            ));
        }

        let drop_dbs: Vec<&str> = db_states
            .iter()
            .filter_map(|(db, s)| (*s == State::Own).then_some(*db))
            .collect();
        let mut drop_users: Vec<&str> = user_states
            .iter()
            .filter_map(|(n, s)| (*s == State::Own).then_some(*n))
            .collect();
        if plan.drop_owner && owner_state == State::Own {
            drop_users.push(plan.owner);
        }

        if drop_dbs.is_empty() && drop_users.is_empty() {
            return Ok(json!({
                "database": plan.database,
                "databases": Vec::<&str>::new(),
                "dropped": false,
                "users": Vec::<&str>::new(),
                "kept": kept,
            }));
        }

        if my_blocked(&mut conn, &drop_dbs, &drop_users).await? {
            return Err(in_use(plan.database));
        }

        // Phase 2: MySQL has no OIDs; re-verify classification immediately before each DROP.
        for &db in &drop_dbs {
            if !mysql::schema_exists(&mut conn, db).await? {
                continue;
            }
            let owner_now = my_read_account(&mut conn, plan.owner, plan.attempt).await?;
            if my_classify_owner(owner_now.as_ref(), plan.adopt_owner) != State::Own
                || !mysql::database_granted(&mut conn, plan.owner, db).await?
            {
                return Err(stale(db));
            }
            if my_blocked(&mut conn, &[db], &[]).await? {
                return Err(in_use(db));
            }
            sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE `{db}`")))
                .execute(&mut conn)
                .await
                .map_err(|err| drop_sqlx_error(db, &err))?;
            if mysql::schema_exists(&mut conn, db).await? {
                return Err(format!(
                    "database.destroy_incomplete: {db} is still on the server"
                ));
            }
            if !plan.drop_owner {
                let escaped = mysql::escape_grant_database(db);
                let _ = sqlx::raw_sql(AssertSqlSafe(format!(
                    "REVOKE ALL PRIVILEGES ON `{escaped}`.* FROM '{}'@'%'",
                    plan.owner
                )))
                .execute(&mut conn)
                .await;
            }
        }
        if !plan.drop_owner
            && owner_state == State::Own
            && let Some(prefix) = plan.test_prefix
        {
            let escaped = mysql::escape_grant_database(prefix);
            let _ = sqlx::raw_sql(AssertSqlSafe(format!(
                "REVOKE ALL PRIVILEGES ON `{escaped}%`.* FROM '{}'@'%'",
                plan.owner
            )))
            .execute(&mut conn)
            .await;
        }

        for user in &drop_users {
            let Some(acc) = my_read_account(&mut conn, user, plan.attempt).await? else {
                continue;
            };
            let ok = if *user == plan.owner {
                my_classify_owner(Some(&acc), plan.adopt_owner) == State::Own
            } else {
                my_classify_extra(Some(&acc)) == State::Own
            };
            if !ok {
                return Err(stale(plan.database));
            }
            if my_blocked(&mut conn, &[], &[*user]).await? {
                return Err(in_use(plan.database));
            }
            sqlx::raw_sql(AssertSqlSafe(format!("DROP USER '{user}'@'%'")))
                .execute(&mut conn)
                .await
                .map_err(|err| drop_sqlx_error(plan.database, &err))?;
            if my_read_account(&mut conn, user, plan.attempt)
                .await?
                .is_some()
            {
                return Err(format!(
                    "database.destroy_incomplete: login {user} is still on the server"
                ));
            }
        }

        Ok(json!({
            "database": plan.database,
            "databases": drop_dbs,
            "dropped": !drop_dbs.is_empty(),
            "users": drop_users,
            "kept": kept,
        }))
    }
    .await;
    let _ = conn.close().await;
    outcome
}

/// Classifies, then refuses or drops (see the module docs). Answers what went and the foreign names that stayed.
pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return super::valkey::user_destroy(ctx, params);
    }
    let plan = Plan::from_params(driver, params)?;
    let admin = session::Admin::from_params(ctx, params)?;
    match driver {
        Driver::Pgsql => {
            let removal = prepare(ctx, &admin, &plan)?;
            removal.check(ctx, &admin)?;
            removal.run(ctx, &admin)?;
            Ok(json!({
                "database": plan.database,
                "databases": removal.databases.iter().map(|(n, _)| n).collect::<Vec<_>>(),
                "dropped": !removal.databases.is_empty(),
                "users": removal.roles.iter().map(|(n, _)| n).collect::<Vec<_>>(),
                "kept": removal.kept,
            }))
        }
        Driver::Mysql => session::block_on(mysql_destroy_async(&admin, &plan))?,
        Driver::Redis => unreachable!(),
    }
}

#[cfg(test)]
#[path = "destroy_tests.rs"]
mod tests;
