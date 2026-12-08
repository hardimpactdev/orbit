//! `database.register` and `database.test_clean`:
//!
//! - `database.register`: proves ownership of an existing SQL database and plain login on a managed
//!   PostgreSQL or MySQL server without re-creating the database or changing its password. Refuses
//!   missing databases, foreign owners, logins with any privilege beyond their own databases
//!   (`privilege`: on PostgreSQL any role membership, on MySQL any global or dynamic privilege
//!   or role), or roles already tagged by another Orbit record, proves authentication over TCP
//!   (both wrong-password refusal and real login), and tags the owner role with the record's
//!   `attempt` so Orbit can manage and safely destroy it later.
//! - `database.test_clean`: resets one or more databases in a connection's recorded test pool so
//!   each slot returns empty and owned by the connection's owner for the next test run. Never
//!   touches the primary database or any database whose ownership is unproven.

use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Connection as _, MySqlConnection, PgConnection};

use super::super::roles::database::Driver;
use super::{
    ADMIN_TIMEOUT, Context, attempt_tag, bool_param, mysql, name_param_max, pg_exec, privilege,
    session, str_param, valid_name_max,
};

/// Maximum databases a single test-clean call may reset: serial test database plus up to 32 workers.
const MAX_TEST_CLEAN_DATABASES: usize = 33;

/// Pure classification result for an existing PostgreSQL role candidate during `database.register`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PgRoleInfo {
    pub oid: i64,
    pub can_login: bool,
    pub has_password: bool,
    /// Orbit's privilege rule (`privilege::PG_ELEVATED`) or `REPLICATION`: an elevated attribute or any membership.
    pub elevated: bool,
    pub tag: Option<String>,
}

/// Validates a PostgreSQL role for registration under Orbit's ownership rules.
pub(super) fn check_pg_role(
    username: &str,
    info: Option<&PgRoleInfo>,
    attempt: &str,
) -> Result<i64, String> {
    let Some(role) = info else {
        return Err(format!(
            "database.ownership_unproven: role {username} does not exist on the server"
        ));
    };
    if role.elevated {
        return Err(format!(
            "database.role_elevated: role {username} holds or inherits elevated privileges"
        ));
    }
    if !role.can_login || !role.has_password {
        return Err(format!(
            "database.owner_login_failed: role {username} cannot log in with a password"
        ));
    }
    if let Some(existing) = role.tag.as_deref()
        && existing != attempt
    {
        return Err(format!(
            "database.name_conflict: role {username} is already owned by another Orbit record"
        ));
    }
    Ok(role.oid)
}

/// Pure classification result for an existing MySQL account during `database.register`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MyAccountInfo {
    pub elsewhere: bool,
    pub elevated: bool,
    pub open: bool,
    pub has_password: bool,
    pub tag: Option<String>,
}

/// Validates a MySQL account for registration under Orbit's ownership rules.
pub(super) fn check_my_account(
    username: &str,
    info: Option<&MyAccountInfo>,
    attempt: &str,
) -> Result<(), String> {
    let Some(acc) = info else {
        return Err(format!(
            "database.ownership_unproven: login {username} does not exist on the server"
        ));
    };
    if acc.elsewhere {
        return Err(format!(
            "database.ownership_unproven: login {username} has accounts at other hosts"
        ));
    }
    if acc.elevated {
        return Err(format!(
            "database.role_elevated: login {username} holds elevated privileges"
        ));
    }
    if !acc.open || !acc.has_password {
        return Err(format!(
            "database.owner_login_failed: login {username} cannot log in with a password"
        ));
    }
    if let Some(existing) = acc.tag.as_deref()
        && existing != attempt
    {
        return Err(format!(
            "database.name_conflict: login {username} is already owned by another Orbit record"
        ));
    }
    Ok(())
}

async fn read_pg_role(
    conn: &mut PgConnection,
    username: &str,
) -> Result<Option<PgRoleInfo>, String> {
    let row: Option<(i64, bool, bool, bool, Option<String>)> =
        sqlx::query_as(AssertSqlSafe(format!(
            "SELECT r.oid::bigint, r.rolcanlogin, r.rolpassword IS NOT NULL, \
                r.rolreplication OR {}, \
                shobj_description(r.oid, 'pg_authid') \
         FROM pg_catalog.pg_authid r WHERE r.rolname = $1::name",
            privilege::PG_ELEVATED
        )))
        .bind(username)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|_| "database.query_failed: failed to read role catalog".to_owned())?;
    Ok(
        row.map(|(oid, can_login, has_password, elevated, tag)| PgRoleInfo {
            oid,
            can_login,
            has_password,
            elevated,
            tag,
        }),
    )
}

async fn pg_prove_login(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let probe = session::probe_password()?;
    if probe.as_str() == password {
        return Err("database.owner_login_failed: probe matched owner password".into());
    }
    let bad = session::pg_options(
        admin.address,
        admin.port,
        username,
        &probe,
        database,
        Some(ADMIN_TIMEOUT),
    );
    match session::connect_within(&bad).await {
        Ok(c) => {
            let _ = c.close().await;
            return Err("database.owner_login_failed: server accepted a wrong password".into());
        }
        Err(err) if !session::auth_refused(&err) => {
            return Err("database.owner_login_failed: owner login probe failed".into());
        }
        Err(_) => {}
    }
    let owner_opts = session::pg_options(
        admin.address,
        admin.port,
        username,
        password,
        database,
        Some(ADMIN_TIMEOUT),
    );
    let mut owner_conn = session::pg_connect(&owner_opts)
        .await
        .map_err(|_| "database.owner_login_failed: owner login failed".to_owned())?;
    let who: Result<(String, String), _> =
        sqlx::query_as("SELECT current_user::text, current_database()::text")
            .fetch_one(&mut owner_conn)
            .await;
    let _ = owner_conn.close().await;
    let (found_user, found_db) =
        who.map_err(|_| "database.owner_login_failed: owner identity query failed".to_owned())?;
    if found_user != username || found_db != database {
        return Err(format!(
            "database.owner_login_failed: login check answered {found_user:?}"
        ));
    }
    Ok(())
}

async fn register_pg_async(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
    attempt: &str,
) -> Result<Option<String>, String> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let inspected = async {
        let role = read_pg_role(&mut conn, username).await?;
        let role_oid = check_pg_role(username, role.as_ref(), attempt)?;
        let db_row: Option<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT datdba::bigint, datlocprovider::text, datlocale \
             FROM pg_catalog.pg_database WHERE datname = $1::name",
        )
        .bind(database)
        .fetch_optional(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to read database catalog".to_owned())?;
        let Some((owner_oid, provider, datlocale)) = db_row else {
            return Err(format!(
                "database.not_found: database {database} does not exist on the server"
            ));
        };
        if owner_oid != role_oid {
            return Err(format!(
                "database.ownership_unproven: database {database} is not owned by {username}"
            ));
        }
        let locale = (provider == "b")
            .then_some(datlocale)
            .flatten()
            .filter(|l| matches!(l.as_str(), "C" | "C.UTF-8"));
        Ok::<_, String>((role_oid, locale))
    }
    .await;
    let _ = conn.close().await;
    let (role_oid, locale) = inspected?;

    // Prove the caller holds the role's actual password over TCP (and wrong passwords are refused).
    pg_prove_login(admin, database, username, password).await?;

    // Tag the role under a catalog lock, re-verifying every ownership invariant before committing.
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let tag_tx = async {
        sqlx::raw_sql("BEGIN; LOCK TABLE pg_catalog.pg_authid IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to lock role catalog".to_owned())?;
        let role = read_pg_role(&mut conn, username).await?;
        let current_oid = check_pg_role(username, role.as_ref(), attempt)?;
        if current_oid != role_oid {
            return Err("database.stale: role changed during registration".into());
        }
        let db_owner: Option<i64> = sqlx::query_scalar(
            "SELECT datdba::bigint FROM pg_catalog.pg_database WHERE datname = $1::name",
        )
        .bind(database)
        .fetch_optional(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to verify database owner".to_owned())?;
        if db_owner != Some(role_oid) {
            return Err(format!(
                "database.ownership_unproven: database {database} is not owned by {username}"
            ));
        }
        pg_exec(
            &mut conn,
            format!("COMMENT ON ROLE \"{username}\" IS '{attempt}'"),
        )
        .await?;
        sqlx::raw_sql("COMMIT")
            .execute(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to commit role tag".to_owned())?;
        Ok::<_, String>(())
    }
    .await;
    if let Err(err) = tag_tx {
        let _ = sqlx::raw_sql("ROLLBACK").execute(&mut conn).await;
        let _ = conn.close().await;
        return Err(err);
    }
    let _ = conn.close().await;
    Ok(locale)
}

async fn read_my_account(
    conn: &mut MySqlConnection,
    username: &str,
) -> Result<Option<MyAccountInfo>, String> {
    let elsewhere = mysql::user_elsewhere(conn, username).await?;
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT CAST(account_locked = 'N' AS SIGNED), \
                CAST(authentication_string <> '' AS SIGNED) \
         FROM mysql.user WHERE User = ? AND Host = '%'",
    )
    .bind(username)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to inspect MySQL account".to_owned())?;
    let Some((open, has_password)) = row else {
        return Ok(None);
    };
    let elevated = privilege::my_elevated(conn, username).await?;
    let tag: Option<String> = sqlx::query_scalar(
        "SELECT JSON_UNQUOTE(JSON_EXTRACT(ATTRIBUTE, '$.attempt')) \
         FROM information_schema.USER_ATTRIBUTES WHERE USER = ? AND HOST = '%'",
    )
    .bind(username)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to inspect MySQL account attributes".to_owned())?
    .flatten();
    Ok(Some(MyAccountInfo {
        elsewhere,
        elevated,
        open: open == 1,
        has_password: has_password == 1,
        tag,
    }))
}

async fn register_my_async(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
    attempt: &str,
) -> Result<(), String> {
    let mut conn = admin.my_connect("mysql").await?;
    let check = async {
        let info = read_my_account(&mut conn, username).await?;
        check_my_account(username, info.as_ref(), attempt)?;
        if !mysql::schema_exists(&mut conn, database).await? {
            return Err(format!(
                "database.not_found: database {database} does not exist on the server"
            ));
        }
        if !mysql::database_granted(&mut conn, username, database).await? {
            return Err(format!(
                "database.ownership_unproven: database {database} is not owned by {username}"
            ));
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    check?;

    // Prove wrong-password refusal and real TCP login as the existing owner.
    let probe = session::probe_password()?;
    if probe.as_str() == password {
        return Err("database.owner_login_failed: probe matched owner password".into());
    }
    match session::connect_within(&session::my_options(
        admin.address,
        admin.port,
        username,
        &probe,
        database,
    ))
    .await
    {
        Ok(c) => {
            let _ = c.close().await;
            return Err("database.owner_login_failed: server accepted a wrong password".into());
        }
        Err(err) if !session::auth_refused(&err) => {
            return Err("database.owner_login_failed: owner login probe failed".into());
        }
        Err(_) => {}
    }
    let owner_opts = session::my_options(admin.address, admin.port, username, password, database);
    let mut owner_conn = session::my_connect(&owner_opts)
        .await
        .map_err(|_| "database.owner_login_failed: owner login failed".to_owned())?;
    let who: Result<(String, Option<String>), _> =
        sqlx::query_as("SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR)")
            .fetch_one(&mut owner_conn)
            .await;
    let _ = owner_conn.close().await;
    let (found_user, found_db) =
        who.map_err(|_| "database.owner_login_failed: owner identity query failed".to_owned())?;
    if found_user != format!("{username}@%") || found_db.as_deref() != Some(database) {
        return Err(format!(
            "database.owner_login_failed: login check answered {found_user:?}"
        ));
    }

    // Re-check and tag the account attribute without modifying its password or privileges.
    let mut conn = admin.my_connect("mysql").await?;
    let tag = async {
        let info = read_my_account(&mut conn, username).await?;
        check_my_account(username, info.as_ref(), attempt)?;
        if !mysql::schema_exists(&mut conn, database).await?
            || !mysql::database_granted(&mut conn, username, database).await?
        {
            return Err(format!(
                "database.ownership_unproven: database {database} is not owned by {username}"
            ));
        }
        sqlx::raw_sql(AssertSqlSafe(format!(
            "ALTER USER '{username}'@'%' ATTRIBUTE '{{\"attempt\":\"{attempt}\"}}'"
        )))
        .execute(&mut conn)
        .await
        .map(drop)
        .map_err(|_| "database.query_failed: failed to tag MySQL owner account".to_owned())?;
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    tag
}

/// `database.register`: proves ownership of an existing SQL database and plain login on a managed
/// server and tags the login with `attempt` without re-creating the database or altering its
/// password.
pub fn register(ctx: &Context, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return Err(
            "database.driver_unsupported: registering an existing database requires a PostgreSQL or MySQL server."
                .into(),
        );
    }
    let db_max = driver.database_name_max();
    let user_max = driver.login_name_max();
    let database = name_param_max(params, "database", db_max)?;
    let user = name_param_max(params, "username", user_max)?;
    let password = str_param(params, "password")?;
    session::check_password(driver, password)?;
    let attempt = str_param(params, "attempt")?;
    if !attempt_tag(attempt) {
        return Err("params.attempt must be 32 lower-case hex digits".into());
    }
    let admin = session::Admin::from_params(ctx, params)?;
    let locale = match driver {
        Driver::Pgsql => {
            if user == "postgres" || user.starts_with("pg_") {
                return Err("database.user_reserved: the owner is a system role".into());
            }
            if database == "postgres" || database.starts_with("template") {
                return Err("database.system_database: the database is a system database".into());
            }
            session::block_on(register_pg_async(&admin, database, user, password, attempt))??
        }
        Driver::Mysql => {
            if mysql::system_database(database) {
                return Err("database.system_database: the database is a system database".into());
            }
            if mysql::reserved_owner(user) {
                return Err("database.user_reserved: the owner is a system account".into());
            }
            session::block_on(register_my_async(&admin, database, user, password, attempt))??;
            None
        }
        Driver::Redis => unreachable!(),
    };
    Ok(json!({
        "database": database,
        "username": user,
        "locale": locale,
        "login_checked": true,
        "registered": true,
    }))
}

// ---- database.test_clean ----

fn parse_clean_databases<'a>(
    driver: Driver,
    params: &'a Value,
    primary: &str,
) -> Result<Vec<&'a str>, String> {
    let max = driver.database_name_max();
    let items = params["databases"]
        .as_array()
        .ok_or("params.databases must be a non-empty list")?;
    if items.is_empty() || items.len() > MAX_TEST_CLEAN_DATABASES {
        return Err(format!(
            "params.databases must hold 1 to {MAX_TEST_CLEAN_DATABASES} database names"
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item
            .as_str()
            .filter(|n| valid_name_max(n, max))
            .ok_or("params.databases holds an invalid database name")?;
        if name == primary {
            return Err("database.test_clean_refused: cannot reset the primary database".into());
        }
        let sys = match driver {
            Driver::Pgsql => name == "postgres" || name.starts_with("template"),
            Driver::Mysql => mysql::system_database(name),
            Driver::Redis => unreachable!(),
        };
        if sys {
            return Err("database.system_database: cannot reset a system database".into());
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

async fn clean_pg_async(
    admin: &session::Admin,
    owner: &str,
    databases: &[&str],
    attempt: Option<&str>,
    adopt_owner: bool,
) -> Result<(), String> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let verified = async {
        let role = read_pg_role(&mut conn, owner).await?;
        let Some(role) = role else {
            return Err(format!(
                "database.ownership_unproven: owner {owner} does not exist"
            ));
        };
        let allowed = !role.elevated
            && (adopt_owner || (attempt.is_some() && role.tag.as_deref() == attempt));
        if !allowed {
            return Err(format!(
                "database.ownership_unproven: owner {owner} is not owned by this connection"
            ));
        }
        for db in databases {
            let row: Option<(i64, i64)> = sqlx::query_as(
                "SELECT oid::bigint, datdba::bigint FROM pg_catalog.pg_database WHERE datname = $1::name",
            )
            .bind(*db)
            .fetch_optional(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to inspect test database".to_owned())?;
            let Some((db_oid, datdba)) = row else {
                return Err(format!(
                    "database.not_found: test database {db} does not exist"
                ));
            };
            if datdba != role.oid {
                return Err(format!(
                    "database.ownership_unproven: test database {db} is not owned by {owner}"
                ));
            }
            let sessions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_catalog.pg_stat_activity \
                 WHERE datid::bigint = $1 AND pid <> pg_backend_pid()",
            )
            .bind(db_oid)
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to check test database sessions".to_owned())?;
            if sessions != 0 {
                return Err(format!(
                    "database.in_use: active sessions are still connected to test database {db}"
                ));
            }
        }
        Ok::<_, String>(role.oid)
    }
    .await;
    let _ = conn.close().await;
    let role_oid = verified?;

    for db in databases {
        let mut inside = admin.pg_connect(db, Some(ADMIN_TIMEOUT)).await?;
        let reset = async {
            let extra_schemas: Vec<String> = sqlx::query_scalar(
                "SELECT nspname::text FROM pg_catalog.pg_namespace \
                 WHERE nspowner::bigint = $1 \
                   AND nspname NOT IN ('public', 'pg_catalog', 'information_schema') \
                   AND nspname NOT LIKE 'pg_%'",
            )
            .bind(role_oid)
            .fetch_all(&mut inside)
            .await
            .map_err(|_| "database.query_failed: failed to list test schemas".to_owned())?;
            for schema in extra_schemas {
                if valid_name_max(&schema, 63) {
                    pg_exec(
                        &mut inside,
                        format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"),
                    )
                    .await?;
                }
            }
            pg_exec(
                &mut inside,
                format!(
                    "DROP SCHEMA IF EXISTS public CASCADE; \
                     CREATE SCHEMA public AUTHORIZATION \"{owner}\"; \
                     REVOKE CREATE ON SCHEMA public FROM PUBLIC; \
                     GRANT ALL ON SCHEMA public TO \"{owner}\""
                ),
            )
            .await?;
            let remaining: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_catalog.pg_tables WHERE schemaname = 'public'",
            )
            .fetch_one(&mut inside)
            .await
            .map_err(|_| {
                "database.query_failed: failed to verify clean test database".to_owned()
            })?;
            if remaining != 0 {
                return Err(format!(
                    "database.test_clean_incomplete: test database {db} still contains tables"
                ));
            }
            Ok::<_, String>(())
        }
        .await;
        let _ = inside.close().await;
        reset?;
    }
    Ok(())
}

async fn clean_my_async(
    admin: &session::Admin,
    owner: &str,
    databases: &[&str],
    attempt: Option<&str>,
    adopt_owner: bool,
) -> Result<(), String> {
    let mut conn = admin.my_connect("mysql").await?;
    let work = async {
        let Some(info) = read_my_account(&mut conn, owner).await? else {
            return Err(format!(
                "database.ownership_unproven: owner {owner} does not exist"
            ));
        };
        let allowed = !info.elsewhere
            && !info.elevated
            && (adopt_owner || (attempt.is_some() && info.tag.as_deref() == attempt));
        if !allowed {
            return Err(format!(
                "database.ownership_unproven: owner {owner} is not owned by this connection"
            ));
        }
        for db in databases {
            if !mysql::schema_exists(&mut conn, db).await? {
                return Err(format!(
                    "database.not_found: test database {db} does not exist"
                ));
            }
            if !mysql::database_granted(&mut conn, owner, db).await? {
                return Err(format!(
                    "database.ownership_unproven: test database {db} is not owned by {owner}"
                ));
            }
            let sessions: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                 WHERE ID <> CONNECTION_ID() AND DB = ?",
            )
            .bind(*db)
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to inspect MySQL sessions".to_owned())?;
            if sessions != 0 {
                return Err(format!(
                    "database.in_use: active sessions are still connected to test database {db}"
                ));
            }
        }
        for db in databases {
            sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE `{db}`")))
                .execute(&mut conn)
                .await
                .map_err(|_| "database.query_failed: failed to drop test database".to_owned())?;
            sqlx::raw_sql(AssertSqlSafe(format!("CREATE DATABASE `{db}`")))
                .execute(&mut conn)
                .await
                .map_err(|_| {
                    "database.query_failed: failed to recreate test database".to_owned()
                })?;
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    work
}

/// `database.test_clean`: resets one or more test databases in a connection's recorded pool.
pub fn test_clean(ctx: &Context, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return Err(
            "database.driver_unsupported: test database pools require a PostgreSQL or MySQL server."
                .into(),
        );
    }
    let db_max = driver.database_name_max();
    let user_max = driver.login_name_max();
    let primary = name_param_max(params, "primary_database", db_max)?;
    let owner = name_param_max(params, "owner", user_max)?;
    let databases = parse_clean_databases(driver, params, primary)?;
    let adopt_owner = bool_param(params, "adopt_owner")?;
    let attempt = match &params["attempt"] {
        Value::Null => None,
        Value::String(a) if attempt_tag(a) => Some(a.as_str()),
        _ => return Err("params.attempt must be 32 lower-case hex digits".into()),
    };
    let admin = session::Admin::from_params(ctx, params)?;
    match driver {
        Driver::Pgsql => {
            if owner == "postgres" || owner.starts_with("pg_") {
                return Err("database.user_reserved: the owner is a system role".into());
            }
            session::block_on(clean_pg_async(
                &admin,
                owner,
                &databases,
                attempt,
                adopt_owner,
            ))??;
        }
        Driver::Mysql => {
            if mysql::reserved_owner(owner) {
                return Err("database.user_reserved: the owner is a system account".into());
            }
            session::block_on(clean_my_async(
                &admin,
                owner,
                &databases,
                attempt,
                adopt_owner,
            ))??;
        }
        Driver::Redis => unreachable!(),
    }
    Ok(json!({
        "cleaned": databases,
        "owner": owner,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";
    const OTHER: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn pg_register_role_checks_refuse_missing_elevated_and_foreign_tags() {
        assert!(
            check_pg_role("app", None, ATTEMPT)
                .unwrap_err()
                .starts_with("database.ownership_unproven:")
        );
        let plain = PgRoleInfo {
            oid: 42,
            can_login: true,
            has_password: true,
            elevated: false,
            tag: None,
        };
        assert_eq!(check_pg_role("app", Some(&plain), ATTEMPT), Ok(42));
        // Same attempt tag is idempotent on resume.
        let same_tag = PgRoleInfo {
            tag: Some(ATTEMPT.into()),
            ..plain.clone()
        };
        assert_eq!(check_pg_role("app", Some(&same_tag), ATTEMPT), Ok(42));
        // Another Orbit record's tag is refused.
        let foreign_tag = PgRoleInfo {
            tag: Some(OTHER.into()),
            ..plain.clone()
        };
        assert!(
            check_pg_role("app", Some(&foreign_tag), ATTEMPT)
                .unwrap_err()
                .starts_with("database.name_conflict:")
        );
        // An elevated attribute or any role membership is refused.
        let bad = PgRoleInfo {
            elevated: true,
            ..plain.clone()
        };
        assert!(
            check_pg_role("app", Some(&bad), ATTEMPT)
                .unwrap_err()
                .starts_with("database.role_elevated:")
        );
        // Locked or passwordless role is refused.
        for bad in [
            PgRoleInfo {
                can_login: false,
                ..plain.clone()
            },
            PgRoleInfo {
                has_password: false,
                ..plain
            },
        ] {
            assert!(
                check_pg_role("app", Some(&bad), ATTEMPT)
                    .unwrap_err()
                    .starts_with("database.owner_login_failed:")
            );
        }
    }

    #[test]
    fn my_register_account_checks_refuse_elsewhere_elevated_and_foreign_tags() {
        assert!(
            check_my_account("app", None, ATTEMPT)
                .unwrap_err()
                .starts_with("database.ownership_unproven:")
        );
        let plain = MyAccountInfo {
            elsewhere: false,
            elevated: false,
            open: true,
            has_password: true,
            tag: None,
        };
        assert_eq!(check_my_account("app", Some(&plain), ATTEMPT), Ok(()));
        assert!(
            check_my_account(
                "app",
                Some(&MyAccountInfo {
                    elsewhere: true,
                    ..plain.clone()
                }),
                ATTEMPT
            )
            .unwrap_err()
            .starts_with("database.ownership_unproven:")
        );
        assert!(
            check_my_account(
                "app",
                Some(&MyAccountInfo {
                    elevated: true,
                    ..plain.clone()
                }),
                ATTEMPT
            )
            .unwrap_err()
            .starts_with("database.role_elevated:")
        );
        assert!(
            check_my_account(
                "app",
                Some(&MyAccountInfo {
                    tag: Some(OTHER.into()),
                    ..plain
                }),
                ATTEMPT
            )
            .unwrap_err()
            .starts_with("database.name_conflict:")
        );
    }

    #[test]
    fn test_clean_never_accepts_primary_or_system_databases() {
        let err = parse_clean_databases(
            Driver::Pgsql,
            &json!({"databases": ["app", "app_test_test_1"]}),
            "app",
        )
        .unwrap_err();
        assert!(err.starts_with("database.test_clean_refused:"), "{err}");
        let err = parse_clean_databases(Driver::Pgsql, &json!({"databases": ["postgres"]}), "app")
            .unwrap_err();
        assert!(err.starts_with("database.system_database:"), "{err}");
        let ok_params = json!({"databases": ["app_test_test_1", "app_test_test_2"]});
        let ok = parse_clean_databases(Driver::Pgsql, &ok_params, "app").unwrap();
        assert_eq!(ok, vec!["app_test_test_1", "app_test_test_2"]);
    }

    /// Real PostgreSQL 18 proof covering all three workstream features in a throwaway Docker container:
    /// 1. `database.register` (refusing elevated/inherited/foreign/wrong-password, preserving pre-existing data & password, tagging role, proving read & strict destroy).
    /// 2. Test database pool (`database.create` multi-DB pool, writing into leased slots, `database.test_clean` wiping leased slot while keeping primary intact, `database.destroy` dropping the whole pool).
    /// 3. Attach-on-create `.env` rendering (`orbit_host::dotenv_edit`) and live TCP connection using the `.env` values.
    ///
    /// Run with:
    /// `ORBIT_PROOF_ADDRESS=192.168.6.20 dev/cargo.sh test -p orbit-agent real_postgres_register_pool_and_attach -- --ignored --nocapture`
    #[test]
    #[ignore = "runs a throwaway PostgreSQL 18 container on Docker"]
    fn real_postgres_register_pool_and_attach() {
        use std::collections::HashMap;
        use std::net::{Ipv4Addr, SocketAddr};

        use super::super::super::roles::database;
        use super::super::{create, destroy, read, server_destroy, user_create};
        use crate::executor::process;

        let address: Ipv4Addr = std::env::var("ORBIT_PROOF_ADDRESS")
            .unwrap_or_else(|_| "192.168.6.20".into())
            .parse()
            .expect("ORBIT_PROOF_ADDRESS");
        let port: u16 = std::env::var("ORBIT_PROOF_PG_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(25499);
        let id = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let prefix = format!("omegaproof-pg-{id}");
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = prefix.clone();
        let slug = "proof-pg";
        let server = database::server(&ctx.roles, Driver::Pgsql, slug, port);
        let root_pw = "pg-proof-root-0123456789abcdef";

        struct Cleanup {
            container: String,
            volume: String,
            env_dir: std::path::PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = orbit_docker::container_ensure(&json!({
                    "name": self.container, "state": "absent", "force": true, "timeout_seconds": 60,
                }));
                let _ = process::run(&["docker", "volume", "rm", "-f", &self.volume], b"", &[]);
                let _ = std::fs::remove_dir_all(&self.env_dir);
            }
        }
        let env_dir = std::path::PathBuf::from(format!("/dev/shm/{prefix}"));
        let _cleanup = Cleanup {
            container: server.container.clone(),
            volume: server.volume.clone(),
            env_dir: env_dir.clone(),
        };

        // Start throwaway PostgreSQL 18 container with tmpfs first-start env, then scrub password env.
        let at = SocketAddr::from((address, port));
        let first_env = Driver::Pgsql.first_start_env(root_pw).unwrap();
        let env_file = database::FirstStart::write(env_dir.to_str().unwrap(), &first_env).unwrap();
        let order1 = database::container_order(&server, &[address], Some(env_file.path()));
        orbit_docker::container_ensure(&order1).expect("first start postgres");
        drop(env_file);
        database::ready(Driver::Pgsql, at).expect("postgres ready on first start");

        orbit_docker::container_ensure(&json!({
            "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
        }))
        .unwrap();
        let order2 = database::container_order(&server, &[address], None);
        orbit_docker::container_ensure(&order2).expect("scrubbed start postgres");
        database::ready(Driver::Pgsql, at).expect("postgres ready after scrub");

        let admin = session::Admin::new(address, port, root_pw);
        let admin_exec = |db: &str, sql_stmt: &str| {
            let opts = admin.pg_options(db, Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&opts)
                    .await
                    .unwrap_or_else(|e| panic!("admin connect to {db}: {e}"));
                let res = sqlx::raw_sql(AssertSqlSafe(sql_stmt.to_owned()))
                    .execute(&mut conn)
                    .await;
                let _ = conn.close().await;
                res.unwrap_or_else(|e| panic!("{sql_stmt}: {e}"));
            })
            .unwrap();
        };
        let login_exec = |user: &str, pw: &str, db: &str, sql_stmt: &str| -> Result<(), String> {
            let opts = session::pg_options(address, port, user, pw, db, Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&opts)
                    .await
                    .map_err(|e| e.to_string())?;
                let res = sqlx::raw_sql(AssertSqlSafe(sql_stmt.to_owned()))
                    .execute(&mut conn)
                    .await
                    .map(drop)
                    .map_err(|e| e.to_string());
                let _ = conn.close().await;
                res
            })?
        };
        let login_scalar =
            |user: &str, pw: &str, db: &str, sql_stmt: &str| -> Result<String, String> {
                let opts = session::pg_options(address, port, user, pw, db, Some(ADMIN_TIMEOUT));
                session::block_on(async {
                    let mut conn = sqlx::ConnectOptions::connect(&opts)
                        .await
                        .map_err(|e| e.to_string())?;
                    let res: Result<String, _> =
                        sqlx::query_scalar(AssertSqlSafe(sql_stmt.to_owned()))
                            .fetch_one(&mut conn)
                            .await;
                    let _ = conn.close().await;
                    res.map_err(|e| e.to_string())
                })?
            };
        let db_exists = |name: &str| -> bool {
            let opts = admin.pg_options("postgres", Some(ADMIN_TIMEOUT));
            session::block_on(async {
                let mut conn = sqlx::ConnectOptions::connect(&opts).await.unwrap();
                let found: bool = sqlx::query_scalar(
                    "SELECT exists(SELECT 1 FROM pg_catalog.pg_database WHERE datname = $1)",
                )
                .bind(name)
                .fetch_one(&mut conn)
                .await
                .unwrap();
                let _ = conn.close().await;
                found
            })
            .unwrap()
        };

        eprintln!(
            "[pg-proof] container ready: {} at {address}:{port}",
            server.container
        );

        // ---- 1. Register an existing database ----
        let existing_pw = "existing-owner-secret-123";
        admin_exec(
            "postgres",
            "CREATE ROLE existing_owner LOGIN PASSWORD 'existing-owner-secret-123'",
        );
        admin_exec(
            "postgres",
            "CREATE DATABASE existing_app OWNER existing_owner",
        );
        login_exec(
            "existing_owner",
            existing_pw,
            "existing_app",
            "CREATE TABLE widgets (id int primary key, name text not null); INSERT INTO widgets VALUES (1, 'kept-across-register')",
        )
        .expect("seed existing_app");

        admin_exec(
            "postgres",
            "CREATE ROLE elevated_owner LOGIN CREATEDB PASSWORD 'elevated-pw'",
        );
        admin_exec(
            "postgres",
            "CREATE DATABASE elevated_db OWNER elevated_owner",
        );
        admin_exec(
            "postgres",
            "CREATE ROLE inherited_owner LOGIN PASSWORD 'inherited-pw'",
        );
        admin_exec("postgres", "GRANT elevated_owner TO inherited_owner");
        admin_exec(
            "postgres",
            "CREATE DATABASE inherited_db OWNER inherited_owner",
        );
        admin_exec(
            "postgres",
            "CREATE ROLE other_plain LOGIN PASSWORD 'other-pw'",
        );

        // Elevated direct role refused.
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "elevated_db",
                "username": "elevated_owner",
                "password": "elevated-pw",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.role_elevated:"), "{err}");

        // Inherited elevated role membership refused.
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "inherited_db",
                "username": "inherited_owner",
                "password": "inherited-pw",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.role_elevated:"), "{err}");

        // A plain role that belongs only to pg_execute_server_program reaches the server's shell: refused.
        admin_exec(
            "postgres",
            "CREATE ROLE program_owner LOGIN PASSWORD 'program-pw'",
        );
        admin_exec(
            "postgres",
            "GRANT pg_execute_server_program TO program_owner",
        );
        admin_exec("postgres", "CREATE DATABASE program_db OWNER program_owner");
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "program_db",
                "username": "program_owner",
                "password": "program-pw",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.role_elevated:"), "{err}");

        // Foreign owner (other_plain does not own existing_app) refused.
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "existing_app",
                "username": "other_plain",
                "password": "other-pw",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.ownership_unproven:"), "{err}");

        // Wrong password refused.
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "existing_app",
                "username": "existing_owner",
                "password": "definitely-wrong-password",
                "attempt": ATTEMPT,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.owner_login_failed:"), "{err}");

        // Valid registration succeeds without recreating the DB or altering its password/data.
        let reg = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "existing_app",
                "username": "existing_owner",
                "password": existing_pw,
                "attempt": ATTEMPT,
            }),
        )
        .expect("register existing_app");
        assert_eq!(reg["registered"], true);

        // Re-registering with a DIFFERENT attempt is refused (already tagged by another Orbit record).
        let err = register(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "existing_app",
                "username": "existing_owner",
                "password": existing_pw,
                "attempt": OTHER,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");

        // Pre-existing row survived untouched and database.read reads it as existing_owner.
        let read_out = read::read(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "database": "existing_app",
                "username": "existing_owner",
                "password": existing_pw,
                "mode": "query",
                "sql": "SELECT name FROM widgets WHERE id = 1",
            }),
        )
        .expect("read registered db");
        assert_eq!(read_out["rows"][0]["name"], "kept-across-register");

        // Registered DB can be destroyed cleanly under strict ownership.
        destroy::destroy(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "existing_app",
                "owner": "existing_owner",
                "users": [],
                "attempt": ATTEMPT,
                "strict": true,
            }),
        )
        .expect("destroy registered db");
        assert!(!db_exists("existing_app"));
        eprintln!(
            "[pg-proof] 1. register passed (elevated/inherited/foreign/wrong-pw refused, data kept, read & strict destroy ok)"
        );

        // ---- 2. Test database pool create, lease/use, release/clean, cleanup, destroy ----
        let pool_attempt = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let pool_pw = "pool-owner-secret-123";
        let pool_dbs = [
            "pool_app",
            "pool_app_test",
            "pool_app_test_test_1",
            "pool_app_test_test_2",
        ];
        create(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "pool_app",
                "databases": pool_dbs,
                "username": "pool_owner",
                "password": pool_pw,
                "attempt": pool_attempt,
            }),
        )
        .expect("create test pool");
        for db_name in pool_dbs {
            assert!(db_exists(db_name), "{db_name} should exist");
        }

        // Write sentinel data to primary, and test tables to slots 1 & 2 (simulating two leased runs).
        login_exec(
            "pool_owner",
            pool_pw,
            "pool_app",
            "CREATE TABLE app_state (v text); INSERT INTO app_state VALUES ('primary-intact')",
        )
        .unwrap();
        login_exec(
            "pool_owner",
            pool_pw,
            "pool_app_test_test_1",
            "CREATE TABLE test_runs (id int); INSERT INTO test_runs VALUES (101)",
        )
        .unwrap();
        login_exec(
            "pool_owner",
            pool_pw,
            "pool_app_test_test_2",
            "CREATE TABLE expired_runs (id int); INSERT INTO expired_runs VALUES (202)",
        )
        .unwrap();

        // Refuses cleaning primary DB.
        let err = test_clean(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "primary_database": "pool_app",
                "owner": "pool_owner",
                "databases": ["pool_app"],
                "attempt": pool_attempt,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.test_clean_refused:"), "{err}");

        // Release slot 1: cleans pool_app_test_test_1, preserves grants, primary untouched, slot 2 untouched.
        let cleaned1 = test_clean(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "primary_database": "pool_app",
                "owner": "pool_owner",
                "databases": ["pool_app_test_test_1"],
                "attempt": pool_attempt,
            }),
        )
        .expect("release clean slot 1");
        assert_eq!(cleaned1["cleaned"], json!(["pool_app_test_test_1"]));
        assert!(
            login_scalar(
                "pool_owner",
                pool_pw,
                "pool_app_test_test_1",
                "SELECT count(*)::text FROM test_runs",
            )
            .is_err(),
            "test_runs should be wiped after release"
        );
        // Owner can immediately create tables again on the cleaned slot.
        login_exec(
            "pool_owner",
            pool_pw,
            "pool_app_test_test_1",
            "CREATE TABLE next_run (id int)",
        )
        .expect("owner still owns public schema after clean");
        assert_eq!(
            login_scalar("pool_owner", pool_pw, "pool_app", "SELECT v FROM app_state",).unwrap(),
            "primary-intact"
        );
        assert_eq!(
            login_scalar(
                "pool_owner",
                pool_pw,
                "pool_app_test_test_2",
                "SELECT id::text FROM expired_runs",
            )
            .unwrap(),
            "202"
        );

        // Cleanup expired slot 2.
        let cleaned2 = test_clean(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "primary_database": "pool_app",
                "owner": "pool_owner",
                "databases": ["pool_app_test_test_2"],
                "attempt": pool_attempt,
            }),
        )
        .expect("cleanup slot 2");
        assert_eq!(cleaned2["cleaned"], json!(["pool_app_test_test_2"]));
        assert!(
            login_scalar(
                "pool_owner",
                pool_pw,
                "pool_app_test_test_2",
                "SELECT count(*)::text FROM expired_runs",
            )
            .is_err()
        );

        // Destroy drops all 4 databases and the owner cleanly.
        destroy::destroy(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "pool_app",
                "databases": pool_dbs,
                "owner": "pool_owner",
                "drop_owner": true,
                "users": [],
                "attempt": pool_attempt,
                "strict": true,
            }),
        )
        .expect("destroy test pool");
        for db_name in pool_dbs {
            assert!(!db_exists(db_name), "{db_name} should be dropped");
        }
        eprintln!(
            "[pg-proof] 2. test pool passed (create, lease/write, release clean, cleanup, full destroy ok)"
        );

        // ---- 3. Attach-on-create .env write & live connection ----
        let attach_attempt = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let attach_pw = "attach-owner-secret-123";
        create(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "attach_app",
                "username": "attach_owner",
                "password": attach_pw,
                "attempt": attach_attempt,
            }),
        )
        .expect("create attach_app");
        let pairs = vec![
            orbit_host::DotenvPair {
                key: "DB_CONNECTION".into(),
                value: "pgsql".into(),
            },
            orbit_host::DotenvPair {
                key: "DB_HOST".into(),
                value: address.to_string(),
            },
            orbit_host::DotenvPair {
                key: "DB_PORT".into(),
                value: port.to_string(),
            },
            orbit_host::DotenvPair {
                key: "DB_DATABASE".into(),
                value: "attach_app".into(),
            },
            orbit_host::DotenvPair {
                key: "DB_USERNAME".into(),
                value: "attach_owner".into(),
            },
            orbit_host::DotenvPair {
                key: "DB_PASSWORD".into(),
                value: attach_pw.into(),
            },
        ];
        let (edited, report) =
            orbit_host::dotenv_edit(b"APP_NAME=Orbit\nAPP_ENV=local\n", &pairs, &[])
                .expect("dotenv_edit");
        assert_eq!(report.added.len(), 6);
        let env_bytes = edited.expect("dotenv changed");
        let env_text = String::from_utf8(env_bytes).unwrap();
        let parsed: HashMap<&str, &str> =
            env_text.lines().filter_map(|l| l.split_once('=')).collect();
        assert_eq!(parsed["DB_CONNECTION"], "pgsql");
        let env_host: Ipv4Addr = parsed["DB_HOST"].parse().unwrap();
        let env_port: u16 = parsed["DB_PORT"].parse().unwrap();
        let opts = session::pg_options(
            env_host,
            env_port,
            parsed["DB_USERNAME"],
            parsed["DB_PASSWORD"],
            parsed["DB_DATABASE"],
            Some(ADMIN_TIMEOUT),
        );
        let (cur_db, cur_user): (String, String) = session::block_on(async {
            let mut conn = sqlx::ConnectOptions::connect(&opts)
                .await
                .expect("connect using .env values");
            let row: (String, String) =
                sqlx::query_as("SELECT current_database()::text, current_user::text")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            let _ = conn.close().await;
            row
        })
        .unwrap();
        assert_eq!(
            (cur_db.as_str(), cur_user.as_str()),
            ("attach_app", "attach_owner")
        );
        eprintln!(
            "[pg-proof] 3. attach-on-create .env live TCP connection passed (db={cur_db} user={cur_user})"
        );

        // ---- 4. A foreign owner is never adopted, and a failed create retries with its attempt ----
        admin_exec(
            "postgres",
            "CREATE ROLE shop_default LOGIN PASSWORD 'foreign-shop-pw'",
        );
        admin_exec("postgres", "CREATE DATABASE shop OWNER shop_default");
        login_exec(
            "shop_default",
            "foreign-shop-pw",
            "shop",
            "CREATE TABLE orders (id int); INSERT INTO orders VALUES (7)",
        )
        .unwrap();
        let shop_attempt = "cccccccccccccccccccccccccccccccc";
        let shop_create = json!({
            "driver": "pgsql",
            "address": address.to_string(),
            "port": port,
            "root_password": root_pw,
            "database": "shop",
            "databases": ["shop", "shop_test"],
            "username": "shop_default",
            "password": "orbit-would-set-this-pw",
            "attempt": shop_attempt,
            "adopt_owner": false,
        });
        let err = create(&ctx, &shop_create).unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");
        assert!(!db_exists("shop_test"), "a refused create makes nothing");
        // The foreign password still works: the create never touched the role.
        assert_eq!(
            login_scalar(
                "shop_default",
                "foreign-shop-pw",
                "shop",
                "SELECT id::text FROM orders"
            )
            .unwrap(),
            "7"
        );
        // Destroying what a failed create left, without adopting the owner, keeps the foreign role and database.
        destroy::destroy(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "shop",
                "databases": ["shop", "shop_test"],
                "owner": "shop_default",
                "drop_owner": true,
                "adopt_owner": false,
                "users": [],
                "attempt": shop_attempt,
                "strict": false,
            }),
        )
        .expect("lenient destroy of a failed create");
        assert!(db_exists("shop"), "the foreign database stays");
        assert_eq!(
            login_scalar(
                "shop_default",
                "foreign-shop-pw",
                "shop",
                "SELECT id::text FROM orders"
            )
            .unwrap(),
            "7"
        );

        // Retry: a create that stopped after making its tagged owner and one database runs again with the same attempt
        // and password and finishes.
        let retry_attempt = "dddddddddddddddddddddddddddddddd";
        let retry_pw = "retry-owner-secret-123";
        let retry_dbs = ["retry_app", "retry_app_test", "retry_app_test_test_1"];
        let retry_create = json!({
            "driver": "pgsql",
            "address": address.to_string(),
            "port": port,
            "root_password": root_pw,
            "database": "retry_app",
            "databases": retry_dbs,
            "username": "retry_owner",
            "password": retry_pw,
            "attempt": retry_attempt,
        });
        create(&ctx, &retry_create).expect("first create");
        admin_exec("postgres", "DROP DATABASE retry_app_test_test_1");
        admin_exec("postgres", "ALTER ROLE retry_owner NOLOGIN");
        create(&ctx, &retry_create).expect("retry with the same attempt");
        for db_name in retry_dbs {
            assert!(db_exists(db_name), "{db_name} exists after the retry");
        }
        login_exec("retry_owner", retry_pw, "retry_app_test_test_1", "SELECT 1").unwrap();
        // Another attempt never takes the tagged owner over.
        let other = json!({"attempt": OTHER, "password": "someone-else-pw-1234"});
        let mut taken = retry_create.clone();
        taken
            .as_object_mut()
            .unwrap()
            .extend(other.as_object().unwrap().clone());
        let err = create(&ctx, &taken).unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");
        login_exec("retry_owner", retry_pw, "retry_app", "SELECT 1").unwrap();
        eprintln!(
            "[pg-proof] 4. foreign owner refused and kept by a lenient destroy; failed create retried with its attempt"
        );

        // 5. database_user.create applies Orbit's privilege rule before it changes anything: a recorded user that
        // gained a role membership keeps its password, and the create is refused.
        admin_exec(
            "postgres",
            "CREATE ROLE member_user LOGIN PASSWORD 'member-old-pw-1234'; \
             GRANT CONNECT ON DATABASE retry_app TO member_user; \
             GRANT pg_read_all_data TO member_user",
        );
        let err = user_create(
            &ctx,
            &json!({
                "driver": "pgsql",
                "address": address.to_string(),
                "port": port,
                "root_password": root_pw,
                "database": "retry_app",
                "owner": "retry_owner",
                "username": "member_user",
                "password": "orbit-would-set-this-pw",
                "read_only": true,
                "known_user": true,
            }),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict:"), "{err}");
        login_exec("member_user", "member-old-pw-1234", "retry_app", "SELECT 1")
            .expect("member_user keeps its password");
        eprintln!("[pg-proof] 5. user create refuses a role member before any change");
        // 6. A container at a server's name that carries another server's labels is never removed; this server's own
        // labelled container is.
        let intruder = format!("{prefix}-db-intruder");
        struct Intruder(String);
        impl Drop for Intruder {
            fn drop(&mut self) {
                let _ = orbit_docker::container_ensure(&json!({
                    "name": self.0, "state": "absent", "force": true, "timeout_seconds": 60,
                }));
            }
        }
        let _intruder = Intruder(intruder.clone());
        let made = process::run(
            &[
                "docker",
                "create",
                "--name",
                &intruder,
                "--label",
                "orbit.role=database",
                "--label",
                &format!("orbit.prefix={prefix}"),
                "--label",
                "orbit.database.server=someone-else",
                "--label",
                "orbit.database.driver=pgsql",
                order1["image"].as_str().unwrap(),
            ],
            b"",
            &[],
        );
        assert!(made.is_ok(), "docker create intruder: {made:?}");
        let err =
            server_destroy(&ctx, &json!({"driver": "pgsql", "slug": "intruder"})).unwrap_err();
        assert!(
            err.starts_with("database.server_container_not_owned:"),
            "{err}"
        );
        assert!(
            orbit_docker::container_meta(&json!({"name": intruder, "timeout_seconds": 30}))
                .unwrap()
                .is_some(),
            "the foreign container stays"
        );
        let own = server_destroy(&ctx, &json!({"driver": "pgsql", "slug": slug}))
            .expect("own server_destroy");
        assert_eq!(own["removed"], true);
        eprintln!(
            "[pg-proof] 6. server destroy keeps a foreign-labelled container and removes its own"
        );
    }
}
