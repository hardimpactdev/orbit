//! Registers an existing database or resets recorded test databases.

use serde_json::{Value, json};
use sqlx::Connection as _;

use super::{
    ADMIN_TIMEOUT, Settings, destroy, mysql, name_param_max, pg_exec, privilege, session,
    str_param, valid_name_max,
};
use crate::server::Driver;

const MAX_TEST_CLEAN_DATABASES: usize = 33;

/// The schemas a test database's owner created besides `public`, for `$1` the owner's role OID.
/// PostgreSQL's own namespaces (`pg_catalog`, `information_schema`, `pg_toast*`, `pg_temp_*`) and
/// anything from initdb (OID below 16384) never count; `LIKE` escapes `_`, so `pgtap` and
/// `pg_custom` do.
const PG_OWNER_SCHEMAS: &str = "FROM pg_catalog.pg_namespace \
     WHERE nspowner::bigint = $1 \
       AND oid::bigint >= 16384 \
       AND nspname NOT IN ('public', 'pg_catalog', 'information_schema') \
       AND nspname NOT LIKE 'pg\\_toast%' ESCAPE '\\' \
       AND nspname NOT LIKE 'pg\\_temp\\_%' ESCAPE '\\'";

/// A PostgreSQL identifier in double quotes, any name the catalog holds.
fn pg_quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) async fn pg_prove_login(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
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

async fn register_pg(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
) -> Result<Option<String>, String> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let row: Option<(String, Option<String>, String, bool, bool)> = sqlx::query_as(concat!(
        "SELECT d.datlocprovider::text, d.datlocale, r.rolname::text,          r.rolcanlogin AND r.rolpassword IS NOT NULL, r.rolreplication OR ",
        privilege::pg_elevated!(),
        " FROM pg_catalog.pg_database d JOIN pg_catalog.pg_authid r ON r.oid = d.datdba           WHERE d.datname = $1::name",
    )).bind(database).fetch_optional(&mut conn).await
        .map_err(|_| "database.query_failed: failed to verify PostgreSQL owner")?;
    let Some((provider, locale, owner, can_login, elevated)) = row else {
        return Err(format!(
            "database.not_found: database {database} does not exist on the server"
        ));
    };
    if owner != username {
        return Err(format!(
            "database.ownership_unproven: database {database} is not owned by {username}"
        ));
    }
    if elevated {
        return Err(format!(
            "database.role_elevated: role {username} holds or inherits elevated privileges"
        ));
    }
    if !can_login {
        return Err(format!(
            "database.owner_login_failed: role {username} cannot log in with a password"
        ));
    }
    pg_prove_login(admin, database, username, password).await?;
    Ok(locale.filter(|locale| provider == "b" && matches!(locale.as_str(), "C" | "C.UTF-8")))
}

async fn register_mysql(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let mut conn = admin.my_connect("mysql").await?;
    if !mysql::schema_exists(&mut conn, database).await? {
        return Err(format!(
            "database.not_found: database {database} does not exist on the server"
        ));
    }
    if mysql::user_elsewhere(&mut conn, username).await?
        || !mysql::database_granted(&mut conn, username, database).await?
    {
        return Err(format!(
            "database.ownership_unproven: database {database} is not owned by {username}"
        ));
    }
    let has_password: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(authentication_string <> '' AS SIGNED) FROM mysql.user WHERE User = ? AND Host = '%'",
    ).bind(username).fetch_optional(&mut conn).await
        .map_err(|_| "database.query_failed: failed to verify MySQL owner credential")?;
    if has_password != Some(1) {
        return Err(format!(
            "database.owner_login_failed: login {username} has no password"
        ));
    }
    let mut owner = mysql::prove_login(admin, database, username, password).await?;
    if privilege::my_session_elevated(&mut owner).await != Some(false) {
        return Err(format!(
            "database.role_elevated: login {username} holds elevated privileges"
        ));
    }
    Ok(())
}

pub fn register(settings: &Settings<'_>, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return Err("database.driver_unsupported: registering an existing database requires a PostgreSQL or MySQL server.".into());
    }
    let database = name_param_max(params, "database", driver.database_name_max())?;
    let user = name_param_max(params, "username", driver.login_name_max())?;
    let password = str_param(params, "password")?;
    session::check_password(driver, password)?;
    if super::reserved_login(driver, user) {
        return Err("database.user_reserved: the owner is a system login".into());
    }
    if super::system_database(driver, database) {
        return Err("database.system_database: the database is a system database".into());
    }
    let admin = session::Admin::from_params(settings, params)?;
    let locale = match driver {
        Driver::Pgsql => session::block_on(register_pg(&admin, database, user, password))??,
        Driver::Mysql => {
            session::block_on(register_mysql(&admin, database, user, password))??;
            None
        }
        Driver::Redis => unreachable!(),
    };
    Ok(
        json!({"database": database, "username": user, "locale": locale, "login_checked": true, "registered": true}),
    )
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
) -> Result<(), String> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let role_oid: i64 =
        sqlx::query_scalar("SELECT oid::bigint FROM pg_roles WHERE rolname = $1::name")
            .bind(owner)
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "database.ownership_unproven: owner does not exist")?;
    for db in databases {
        match super::pg_database_owner_matches(&mut conn, db, owner).await? {
            Some(true) => destroy::pg_idle(&mut conn, db).await?,
            Some(false) => {
                return Err(format!(
                    "database.ownership_unproven: test database {db} is not owned by {owner}"
                ));
            }
            None => {
                return Err(format!(
                    "database.not_found: test database {db} does not exist"
                ));
            }
        }
    }

    for db in databases {
        let mut inside = admin.pg_connect(db, Some(ADMIN_TIMEOUT)).await?;
        let reset = async {
            let extra_schemas: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT nspname::text {PG_OWNER_SCHEMAS} ORDER BY 1"
            )))
            .bind(role_oid)
            .fetch_all(&mut inside)
            .await
            .map_err(|_| "database.query_failed: failed to list test schemas".to_owned())?;
            for schema in extra_schemas {
                pg_exec(
                    &mut inside,
                    format!("DROP SCHEMA IF EXISTS {} CASCADE", pg_quote(&schema)),
                )
                .await?;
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
            let remaining: (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT (SELECT count(*) FROM pg_catalog.pg_tables WHERE schemaname = 'public'), \
                        (SELECT count(*) {PG_OWNER_SCHEMAS})"
            )))
            .bind(role_oid)
            .fetch_one(&mut inside)
            .await
            .map_err(|_| {
                "database.query_failed: failed to verify clean test database".to_owned()
            })?;
            if remaining != (0, 0) {
                return Err(format!(
                    "database.test_clean_incomplete: test database {db} still contains tables or schemas"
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
) -> Result<(), String> {
    let mut conn = admin.my_connect("mysql").await?;
    for db in databases {
        if !mysql::database_granted(&mut conn, owner, db).await? {
            return Err(format!(
                "database.ownership_unproven: test database {db} is not owned by {owner}"
            ));
        }
        // A retry can find the slot missing if a previous reset dropped it before being interrupted.
        destroy::my_idle(&mut conn, db).await?;
    }
    for db in databases {
        mysql::exec(&mut conn, format!("DROP DATABASE IF EXISTS `{db}`")).await?;
        mysql::exec(&mut conn, format!("CREATE DATABASE `{db}`")).await?;
    }
    Ok(())
}

/// `database.test_clean`: resets one or more test databases in a connection's recorded pool.
pub fn test_clean(settings: &Settings<'_>, params: &Value) -> Result<Value, String> {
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
    let admin = session::Admin::from_params(settings, params)?;
    match driver {
        Driver::Pgsql => {
            if owner == "postgres" || owner.starts_with("pg_") {
                return Err("database.user_reserved: the owner is a system role".into());
            }
            session::block_on(clean_pg_async(&admin, owner, &databases))??;
        }
        Driver::Mysql => {
            if mysql::reserved_owner(owner) {
                return Err("database.user_reserved: the owner is a system account".into());
            }
            session::block_on(clean_my_async(&admin, owner, &databases))??;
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

    #[test]
    fn catalog_schema_names_are_quoted_not_skipped() {
        assert_eq!(pg_quote("pgtap"), "\"pgtap\"");
        assert_eq!(pg_quote("pg_custom"), "\"pg_custom\"");
        assert_eq!(pg_quote("tenant-42"), "\"tenant-42\"");
        assert_eq!(pg_quote("a\"b"), "\"a\"\"b\"");
        assert_eq!(
            pg_quote("x\"; DROP DATABASE y; --"),
            "\"x\"\"; DROP DATABASE y; --\""
        );
        // `_` is escaped in every LIKE, so only PostgreSQL's own `pg_toast*` and `pg_temp_*` are skipped.
        assert!(!PG_OWNER_SCHEMAS.contains("'pg_%'"));
        assert!(PG_OWNER_SCHEMAS.contains(r"NOT LIKE 'pg\_toast%' ESCAPE '\'"));
        assert!(PG_OWNER_SCHEMAS.contains(r"NOT LIKE 'pg\_temp\_%' ESCAPE '\'"));
    }

    /// Resets a test database on a throwaway PostgreSQL server (see `users_on_a_real_server` in `lib.rs` for the
    /// container): every schema the owner created goes, `pgtap`, `pg_custom` and quoted names included.
    #[test]
    #[ignore = "needs a PostgreSQL container; see the doc comment"]
    fn test_clean_drops_every_owner_schema_on_a_real_server() {
        let t = crate::pg_test::Target::from_env();
        t.admin_exec(
            "postgres",
            "DROP DATABASE IF EXISTS pool_test_1 WITH (FORCE)",
        );
        t.admin_exec("postgres", "DROP ROLE IF EXISTS pool_owner");
        t.admin_exec(
            "postgres",
            "CREATE ROLE pool_owner LOGIN PASSWORD 'pool-pw'",
        );
        t.admin_exec("postgres", "CREATE DATABASE pool_test_1 OWNER pool_owner");
        t.admin_exec(
            "pool_test_1",
            "CREATE SCHEMA pgtap AUTHORIZATION pool_owner;
             CREATE SCHEMA \"tenant-42\" AUTHORIZATION pool_owner;
             CREATE SCHEMA \"a\"\"b\" AUTHORIZATION pool_owner;
             SET allow_system_table_mods = on;
             CREATE SCHEMA pg_custom AUTHORIZATION pool_owner;
             RESET allow_system_table_mods;
             CREATE SCHEMA kept_by_admin;
             CREATE TABLE public.items (id int);
             CREATE TABLE pgtap.plan (id int);
             CREATE TABLE \"tenant-42\".rows (id int);
             CREATE TABLE \"a\"\"b\".rows (id int);
             CREATE TABLE pg_custom.rows (id int);",
        );
        let admin = t.admin();
        session::block_on(clean_pg_async(&admin, "pool_owner", &["pool_test_1"]))
            .unwrap()
            .unwrap();
        let options = admin.pg_options("pool_test_1", None);
        let schemas: Vec<String> = session::block_on(async {
            let mut conn = sqlx::ConnectOptions::connect(&options).await.unwrap();
            let rows = sqlx::query_scalar(
                "SELECT nspname::text FROM pg_catalog.pg_namespace \
                 WHERE nspname NOT IN ('pg_catalog', 'information_schema') AND nspname NOT LIKE 'pg\\_to%' \
                 ORDER BY 1",
            )
            .fetch_all(&mut conn)
            .await
            .unwrap();
            let _ = conn.close().await;
            rows
        })
        .unwrap();
        t.admin_exec(
            "postgres",
            "DROP DATABASE IF EXISTS pool_test_1 WITH (FORCE)",
        );
        t.admin_exec("postgres", "DROP ROLE IF EXISTS pool_owner");
        assert_eq!(schemas, ["kept_by_admin", "public"]);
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
}
