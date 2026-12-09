//! Drops recorded database names and users, keeping shared owners and live databases.

use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, MySqlConnection, PgConnection};

use super::{
    ADMIN_TIMEOUT, Settings, create_databases_param, mysql, name_param_max, pg_exec, session,
    valid_name_max,
};
use crate::server::Driver;

struct Plan<'a> {
    primary: &'a str,
    databases: Vec<&'a str>,
    owner: &'a str,
    drop_owner: bool,
    test_prefix: Option<&'a str>,
    users: Vec<&'a str>,
}

impl<'a> Plan<'a> {
    fn parse(driver: Driver, params: &'a Value) -> Result<Self, String> {
        let db_max = driver.database_name_max();
        let login_max = driver.login_name_max();
        let primary = name_param_max(params, "database", db_max)?;
        let databases = create_databases_param(params, primary, db_max)?;
        if databases
            .iter()
            .any(|name| super::system_database(driver, name))
        {
            return Err("database.system_database: cannot remove a system database".into());
        }
        let owner = name_param_max(params, "owner", login_max)?;
        if super::reserved_login(driver, owner) {
            return Err("database.user_reserved: cannot remove a system login".into());
        }
        let drop_owner = match &params["drop_owner"] {
            Value::Null => true,
            Value::Bool(value) => *value,
            _ => return Err("params.drop_owner must be a boolean".into()),
        };
        let test_prefix = match &params["test_prefix"] {
            Value::Null => None,
            Value::String(value) if valid_name_max(value, db_max) => Some(value.as_str()),
            _ => return Err("params.test_prefix is invalid".into()),
        };
        let mut users = params["users"]
            .as_array()
            .ok_or("params.users must be a list")?
            .iter()
            .map(|user| {
                user["name"]
                    .as_str()
                    .filter(|name| {
                        valid_name_max(name, login_max)
                            && !super::reserved_login(driver, name)
                            && *name != owner
                    })
                    .ok_or_else(|| "params.users holds an invalid name".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?;
        if drop_owner {
            users.push(owner);
        }
        users.sort_unstable();
        users.dedup();
        Ok(Self {
            primary,
            databases,
            owner,
            drop_owner,
            test_prefix,
            users,
        })
    }
}

fn in_use(name: &str) -> String {
    format!("database.in_use: {name} has active sessions or dependent objects")
}

fn wrong_owner(database: &str, owner: &str) -> String {
    format!("database.ownership_unproven: {database} is not owned by {owner}")
}

pub(super) async fn pg_idle(conn: &mut PgConnection, database: &str) -> Result<(), String> {
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_stat_activity WHERE datname::text = $1 AND pid <> pg_backend_pid()) \
         OR EXISTS (SELECT FROM pg_replication_slots WHERE database::text = $1) \
         OR EXISTS (SELECT FROM pg_prepared_xacts WHERE database::text = $1) \
         OR EXISTS (SELECT FROM pg_subscription s JOIN pg_database d ON d.oid = s.subdbid WHERE d.datname::text = $1)",
    ).bind(database).fetch_one(conn).await
        .map_err(|_| "database.query_failed: failed to check PostgreSQL database use")?;
    if busy { Err(in_use(database)) } else { Ok(()) }
}

async fn drop_pg(admin: &session::Admin, plan: &Plan<'_>) -> Result<Value, String> {
    let mut conn = admin.pg_connect("postgres", Some(ADMIN_TIMEOUT)).await?;
    let mut names = Vec::new();
    for db in &plan.databases {
        match super::pg_database_owner_matches(&mut conn, db, plan.owner).await? {
            Some(true) => {
                pg_idle(&mut conn, db).await?;
                names.push(*db);
            }
            Some(false) => return Err(wrong_owner(db, plan.owner)),
            None => {}
        }
    }
    let users: Vec<String> =
        sqlx::query_scalar("SELECT rolname::text FROM pg_roles WHERE rolname::text = ANY($1)")
            .bind(&plan.users)
            .fetch_all(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to read PostgreSQL users")?;
    // Refuse to drop a login with dependencies outside the databases being removed.
    let outside: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM pg_shdepend dep JOIN pg_roles r ON r.oid = dep.refobjid \
         WHERE dep.refclassid = 'pg_authid'::regclass AND r.rolname::text = ANY($1) \
         AND dep.dbid NOT IN (SELECT oid FROM pg_database WHERE datname::text = ANY($2)) \
         AND NOT (dep.dbid = 0 AND dep.classid = 'pg_database'::regclass \
             AND dep.objid IN (SELECT oid FROM pg_database WHERE datname::text = ANY($2))))",
    )
    .bind(&plan.users)
    .bind(&names)
    .fetch_one(&mut conn)
    .await
    .map_err(|_| "database.query_failed: failed to check PostgreSQL login dependencies")?;
    if outside {
        return Err(in_use(plan.owner));
    }
    for db in &names {
        sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE IF EXISTS \"{db}\"")))
            .execute(&mut conn)
            .await
            .map_err(|error| {
                if session::in_use_error(&error) {
                    in_use(db)
                } else {
                    "database.query_failed: PostgreSQL DROP DATABASE failed".into()
                }
            })?;
    }
    for user in &users {
        pg_exec(&mut conn, format!("DROP ROLE IF EXISTS \"{user}\"")).await?;
    }
    Ok(result(plan.primary, &names, &users))
}

pub(super) async fn my_idle(conn: &mut MySqlConnection, database: &str) -> Result<(), String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM performance_schema.processlist WHERE ID <> CONNECTION_ID() AND DB = ?",
    ).bind(database).fetch_one(conn).await
        .map_err(|_| "database.query_failed: failed to check MySQL database use")?;
    if count > 0 {
        Err(in_use(database))
    } else {
        Ok(())
    }
}

async fn drop_mysql(admin: &session::Admin, plan: &Plan<'_>) -> Result<Value, String> {
    let mut conn = admin.my_connect("mysql").await?;
    let mut names = Vec::new();
    for db in &plan.databases {
        if mysql::schema_exists(&mut conn, db).await? {
            if !mysql::database_granted(&mut conn, plan.owner, db).await? {
                return Err(wrong_owner(db, plan.owner));
            }
            my_idle(&mut conn, db).await?;
            names.push(*db);
        }
    }
    let mut scopes: Vec<_> = plan
        .databases
        .iter()
        .map(|db| mysql::escape_grant_database(db))
        .collect();
    if let Some(prefix) = plan.test_prefix {
        scopes.push(format!("{}%", mysql::escape_grant_database(prefix)));
    }
    let mut users = Vec::new();
    for user in &plan.users {
        if mysql::account_exists(&mut conn, user).await? {
            // A registered owner can have legitimate grants on other databases.
            let grants: Vec<String> = sqlx::query_scalar(
                "SELECT CAST(Db AS CHAR) FROM mysql.db WHERE User = ? AND Host = '%'",
            )
            .bind(user)
            .fetch_all(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to check MySQL login scopes")?;
            if grants.iter().any(|grant| !scopes.contains(grant)) {
                return Err(in_use(user));
            }
            users.push((*user).to_owned());
        }
    }
    for db in &names {
        mysql::exec(&mut conn, format!("DROP DATABASE IF EXISTS `{db}`")).await?;
    }
    if !plan.drop_owner {
        for db in &plan.databases {
            if mysql::database_granted(&mut conn, plan.owner, db).await? {
                let target = mysql::escape_grant_database(db);
                mysql::exec(
                    &mut conn,
                    format!(
                        "REVOKE ALL PRIVILEGES ON `{target}`.* FROM '{}'@'%'",
                        plan.owner
                    ),
                )
                .await?;
            }
        }
        if let Some(prefix) = plan.test_prefix {
            let target = format!("{}%", mysql::escape_grant_database(prefix));
            mysql::revoke_scope(&mut conn, plan.owner, &target).await?;
        }
    }
    for user in &users {
        mysql::exec(&mut conn, format!("DROP USER IF EXISTS '{user}'@'%'")).await?;
    }
    Ok(result(plan.primary, &names, &users))
}

fn result(primary: &str, databases: &[&str], users: &[String]) -> Value {
    json!({"database": primary, "databases": databases, "dropped": !databases.is_empty(), "users": users, "kept": []})
}

pub fn destroy(settings: &Settings<'_>, params: &Value) -> Result<Value, String> {
    let driver = session::driver(params)?;
    if driver == Driver::Redis {
        return super::valkey::user_destroy(settings, params);
    }
    let plan = Plan::parse(driver, params)?;
    let admin = session::Admin::from_params(settings, params)?;
    match driver {
        Driver::Pgsql => session::block_on(drop_pg(&admin, &plan))?,
        Driver::Mysql => session::block_on(drop_mysql(&admin, &plan))?,
        Driver::Redis => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_system_names_and_keeps_a_shared_owner() {
        let mut params = json!({
            "database": "app", "databases": ["app", "app_test"],
            "owner": "example", "drop_owner": false, "users": [{"name": "reader"}],
        });
        let plan = Plan::parse(Driver::Pgsql, &params).unwrap();
        assert_eq!(plan.users, ["reader"]);
        params["databases"][1] = json!("template1");
        assert!(Plan::parse(Driver::Pgsql, &params).is_err());
    }
}
