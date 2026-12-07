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
use sqlx::{AssertSqlSafe, Connection as _, PgConnection};

use super::{ADMIN_TIMEOUT, Context, attempt_tag, name_param, session, valid_name};

/// Parameterized catalog read of the plan's roles (oid, elevated flags, replication, attempt tag).
pub(super) const ROLES_READ_SQL: &str = "SELECT rolname::text, oid::bigint, \
     rolsuper OR rolcreatedb OR rolcreaterole OR rolbypassrls, \
     rolreplication, \
     coalesce(shobj_description(oid, 'pg_authid') = $2::text, false) \
     FROM pg_catalog.pg_authid WHERE rolname::text = ANY($1)";

/// Parameterized catalog read of the plan's database (oid, owner oid, allow_connections).
pub(super) const DATABASE_READ_SQL: &str = "SELECT oid::bigint, datdba::bigint, datallowconn \
     FROM pg_catalog.pg_database WHERE datname = $1::name";

/// Parameterized blocker count for a database: sessions, replication slots, prepared transactions and subscriptions.
pub(super) const DB_BLOCKERS_SQL: &str = "SELECT count(*) FROM (\
     SELECT 1 FROM pg_catalog.pg_stat_activity WHERE datid::bigint = $1 AND pid <> pg_backend_pid() \
     UNION ALL SELECT 1 FROM pg_catalog.pg_replication_slots WHERE datoid::bigint = $1 \
     UNION ALL SELECT 1 FROM pg_catalog.pg_prepared_xacts WHERE database = $2::name \
     UNION ALL SELECT 1 FROM pg_catalog.pg_subscription WHERE subdbid::bigint = $1\
     ) blockers";

/// Parameterized blocker count for roles outside the database being dropped (what the logins own or are granted inside
/// the database goes with it, and so does the database itself).
pub(super) const ROLE_BLOCKERS_OUTSIDE_DB_SQL: &str = "SELECT count(*) FROM pg_catalog.pg_shdepend dep \
     WHERE dep.refclassid = 'pg_catalog.pg_authid'::regclass \
       AND dep.refobjid::bigint = ANY($1) \
       AND dep.dbid::bigint <> $2 \
       AND NOT (dep.dbid = 0 AND dep.classid = 'pg_catalog.pg_database'::regclass AND dep.objid::bigint = $2)";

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

/// Parameterized verification that neither the dropped database OID nor any dropped role OID remains.
const REMAINING_SQL: &str = "SELECT (SELECT count(*) FROM pg_catalog.pg_database WHERE oid::bigint = $1) \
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
    /// SUPERUSER, CREATEDB, CREATEROLE or BYPASSRLS.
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
    pub(super) owner: &'a str,
    /// The recorded extra logins and whether each record holds REPLICATION.
    pub(super) users: Vec<(&'a str, bool)>,
    /// The connection's create attempt; a connection with none has no provable owner.
    pub(super) attempt: Option<&'a str>,
    /// The create succeeded: a foreign name refuses the removal instead of staying.
    pub(super) strict: bool,
}

fn reserved(name: &str) -> bool {
    name == "postgres" || name.starts_with("pg_")
}

impl<'a> Plan<'a> {
    pub(super) fn from_params(params: &'a Value) -> Result<Self, String> {
        let database = name_param(params, "database")?;
        let owner = name_param(params, "owner")?;
        let users = params["users"]
            .as_array()
            .ok_or("params.users must be a list")?
            .iter()
            .map(|u| {
                let name = u["name"]
                    .as_str()
                    .filter(|n| valid_name(n) && !reserved(n) && *n != owner)
                    .ok_or("params.users holds an invalid name")?;
                let replication = u["replication"]
                    .as_bool()
                    .ok_or("params.users holds a user without replication")?;
                Ok((name, replication))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if reserved(owner) {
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
            owner,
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
    database: Option<Held>,
}

/// Every name of the plan, classified.
#[derive(Debug)]
pub(super) struct Classified<'a> {
    owner: (State, Option<i64>),
    users: Vec<(&'a str, State, Option<i64>)>,
    database: (State, Option<Held>),
}

fn classify<'a>(plan: &Plan<'a>, found: &Found) -> Classified<'a> {
    let state = |role: Option<&Role>, own: &dyn Fn(&Role) -> bool| match role {
        None => State::Absent,
        Some(r) if !r.elevated && own(r) => State::Own,
        Some(_) => State::Foreign,
    };
    let owner_role = found.roles.get(plan.owner);
    let owner = state(owner_role, &|r| r.tagged && !r.replication);
    let users = plan
        .users
        .iter()
        .map(|(name, replication)| {
            let role = found.roles.get(*name);
            let s = state(role, &|r| *replication || !r.replication);
            (*name, s, role.map(|r| r.oid))
        })
        .collect();
    let database = match found.database {
        None => (State::Absent, None),
        Some(held) => {
            let own = owner == State::Own && owner_role.map(|r| r.oid) == Some(held.owner);
            (if own { State::Own } else { State::Foreign }, Some(held))
        }
    };
    Classified {
        owner: (owner, owner_role.map(|r| r.oid)),
        users,
        database,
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
        if self.database.0 == State::Foreign {
            names.push(plan.database);
        }
        names
    }

    fn own_database(&self) -> Option<Held> {
        (self.database.0 == State::Own)
            .then_some(self.database.1)
            .flatten()
    }

    /// The logins to drop, extra users first, each bound to its OID.
    fn own_roles(&self, plan: &Plan<'a>) -> Vec<(&'a str, i64)> {
        let mut roles: Vec<_> = self
            .users
            .iter()
            .filter_map(|(n, s, oid)| (*s == State::Own).then_some((*n, (*oid)?)))
            .collect();
        if let (State::Own, Some(oid)) = self.owner {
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
    let db_row: Option<(i64, i64, bool)> = sqlx::query_as(DATABASE_READ_SQL)
        .bind(plan.database)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to read database catalog".to_owned())?;
    if let Some((oid, owner, allow_connections)) = db_row {
        found.database = Some(Held {
            oid,
            owner,
            allow_connections,
        });
    }
    Ok(found)
}

async fn blockers_count(
    conn: &mut PgConnection,
    database: Option<(&str, i64)>,
    roles: &[(&str, i64)],
) -> Result<i64, String> {
    let mut total = 0_i64;
    if let Some((name, oid)) = database {
        let count: i64 = sqlx::query_scalar(DB_BLOCKERS_SQL)
            .bind(oid)
            .bind(name)
            .fetch_one(&mut *conn)
            .await
            .map_err(|_| "database.query_failed: failed to count database blockers".to_owned())?;
        total += count;
    }
    if !roles.is_empty() {
        let role_oids: Vec<i64> = roles.iter().map(|(_, oid)| *oid).collect();
        let count: i64 = match database {
            Some((_, db_oid)) => sqlx::query_scalar(ROLE_BLOCKERS_OUTSIDE_DB_SQL)
                .bind(&role_oids)
                .bind(db_oid)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| "database.query_failed: failed to count role blockers".to_owned())?,
            None => sqlx::query_scalar(ROLE_BLOCKERS_ALL_SQL)
                .bind(&role_oids)
                .fetch_one(&mut *conn)
                .await
                .map_err(|_| "database.query_failed: failed to count role blockers".to_owned())?,
        };
        total += count;
    }
    Ok(total)
}

async fn restore_database(
    ctx: &Context,
    admin: &session::Admin,
    name: &str,
    held: Held,
) -> Result<(), String> {
    let mut conn = admin.connect(ctx, "postgres", Some(ADMIN_TIMEOUT)).await?;
    let res = async {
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
            .map_err(|_| "database.query_failed: failed to restore ALLOW_CONNECTIONS".to_owned())?;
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
    database: Option<Held>,
    roles: Vec<(&'a str, i64)>,
    kept: Vec<&'a str>,
}

/// Reads and classifies every name of the plan. A strict plan with a foreign name is `database.ownership_unproven`.
pub(super) fn prepare<'a>(
    ctx: &Context,
    admin: &session::Admin,
    plan: &Plan<'a>,
) -> Result<Removal<'a>, String> {
    let found = session::block_on(async {
        let mut conn = admin.connect(ctx, "postgres", Some(ADMIN_TIMEOUT)).await?;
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
        database: classified.own_database(),
        roles: classified.own_roles(plan),
        kept,
    })
}

impl Removal<'_> {
    fn bound_database(&self) -> Option<(&str, Held)> {
        self.database.map(|held| (self.name, held))
    }

    /// Refuses while anything uses what would go; nothing has changed yet.
    pub(super) fn check(&self, ctx: &Context, admin: &session::Admin) -> Result<(), String> {
        if self.database.is_none() && self.roles.is_empty() {
            return Ok(());
        }
        let blockers = session::block_on(async {
            let mut conn = admin.connect(ctx, "postgres", Some(ADMIN_TIMEOUT)).await?;
            let count = blockers_count(
                &mut conn,
                self.bound_database().map(|(n, h)| (n, h.oid)),
                &self.roles,
            )
            .await;
            let _ = conn.close().await;
            count
        })??;
        if blockers != 0 {
            return Err(in_use(self.name));
        }
        Ok(())
    }

    /// Runs the drop; on failure, restores the database's `ALLOW_CONNECTIONS`. Then proves each name is gone.
    pub(super) fn run(&self, ctx: &Context, admin: &session::Admin) -> Result<(), String> {
        if self.database.is_none() && self.roles.is_empty() {
            return Ok(());
        }
        let database = self.bound_database();
        session::block_on(async {
            let mut conn = admin.connect(ctx, "postgres", Some(ADMIN_TIMEOUT)).await?;
            let mut fenced = false;
            let outcome = async {
                if let Some((name, held)) = database {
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
                    fenced = true;
                    if blockers_count(&mut conn, Some((name, held.oid)), &self.roles).await? != 0 {
                        return Err(in_use(name));
                    }
                    sqlx::raw_sql(AssertSqlSafe(drop_database_sql(name)))
                        .execute(&mut conn)
                        .await
                        .map_err(|err| drop_sqlx_error(name, &err))?;
                    fenced = false;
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
                let role_oids: Vec<i64> = self.roles.iter().map(|(_, oid)| *oid).collect();
                let left: i64 = sqlx::query_scalar(REMAINING_SQL)
                    .bind(self.database.map_or(0_i64, |h| h.oid))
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
                if fenced
                    && let Some((db, held)) = database
                    && let Err(restore_err) = restore_database(ctx, admin, db, held).await
                {
                    return Err(format!(
                        "{error}; restoring ALLOW_CONNECTIONS on {db} failed too: {restore_err}"
                    ));
                }
                return Err(error);
            }
            Ok(())
        })?
    }
}

/// Classifies, then refuses or drops (see the module docs). Answers what went and the foreign names that stayed.
pub fn destroy(ctx: &Context, params: &Value) -> Result<Value, String> {
    let plan = Plan::from_params(params)?;
    let admin = session::Admin::from_params(params)?;
    let removal = prepare(ctx, &admin, &plan)?;
    removal.check(ctx, &admin)?;
    removal.run(ctx, &admin)?;
    Ok(json!({
        "database": plan.database,
        "dropped": removal.database.is_some(),
        "users": removal.roles.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "kept": removal.kept,
    }))
}

#[cfg(test)]
#[path = "destroy_tests.rs"]
mod tests;
