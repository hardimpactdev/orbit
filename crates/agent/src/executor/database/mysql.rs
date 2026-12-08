//! MySQL database lifecycle and scoped account grants.

use sqlx::mysql::MySqlConnection;
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroizing;

use super::{UserSpec, session};

/// Silences server-side query logging and ensures standard backslash escaping before issuing
/// credential DDL (from Orbit's `sql_user.rs`).
const MY_QUIET: &str = "SET SESSION sql_log_off = 1; SET SESSION long_query_time = 31536000; \
    SET SESSION sql_mode = REPLACE(REPLACE(@@sql_mode, ',NO_BACKSLASH_ESCAPES', ''), 'NO_BACKSLASH_ESCAPES', '')";

/// Escapes MySQL database-grant wildcards so `_` and `%` match only themselves when
/// `partial_revokes` is `OFF` (Orbit's `mysql.rs::escape_grant_database`).
pub fn escape_grant_database(database: &str) -> String {
    let mut escaped = String::with_capacity(database.len());
    for ch in database.chars() {
        if matches!(ch, '_' | '%') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// One MySQL string literal under the default SQL mode: backslash and single quote are escaped
/// (Orbit's `sql_create.rs::mysql_literal`).
pub fn literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

/// Names MySQL keeps for itself as owner logins (Orbit's `sql_create.rs::reserved`).
pub fn reserved_owner(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mysql") || matches!(lower.as_str(), "root" | "public")
}

/// Names MySQL keeps for itself as extra database users (Orbit's `sql_user.rs`).
pub fn reserved_user(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("mysql")
        || matches!(
            lower.as_str(),
            "root" | "mysql" | "sys" | "public" | "mariadb"
        )
}

/// Databases MySQL keeps for itself (Orbit's `sql_create.rs::system_database`).
pub fn system_database(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "mysql" | "sys" | "information_schema" | "performance_schema"
    )
}

pub(super) async fn exec(conn: &mut MySqlConnection, sql: String) -> Result<(), String> {
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(conn)
        .await
        .map(drop)
        .map_err(|_| "database.query_failed: the MySQL statement failed".to_owned())
}

async fn quiet(conn: &mut MySqlConnection) -> Result<(), String> {
    sqlx::raw_sql(MY_QUIET)
        .execute(conn)
        .await
        .map(drop)
        .map_err(|_| "database.query_failed: failed to prepare quiet MySQL session".to_owned())
}

/// Whether MySQL holds any account of `name` at a host other than `%`.
pub async fn user_elsewhere(conn: &mut MySqlConnection, name: &str) -> Result<bool, String> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host <> '%'")
            .bind(name)
            .fetch_one(conn)
            .await
            .map_err(|_| "database.query_failed: failed to inspect MySQL user hosts".to_owned())?;
    Ok(count != 0)
}

/// Whether `owner@%` holds `Create_priv` and `Drop_priv` on `database` (`mysql.db`).
pub async fn database_granted(
    conn: &mut MySqlConnection,
    owner: &str,
    database: &str,
) -> Result<bool, String> {
    let escaped = escape_grant_database(database);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mysql.db \
         WHERE User = ? AND Host = '%' AND Db = ? AND Create_priv = 'Y' AND Drop_priv = 'Y'",
    )
    .bind(owner)
    .bind(&escaped)
    .fetch_one(conn)
    .await
    .map_err(|_| "database.query_failed: failed to inspect MySQL database grants".to_owned())?;
    Ok(count == 1)
}

/// Whether `database` exists in `information_schema.SCHEMATA`.
pub async fn schema_exists(conn: &mut MySqlConnection, database: &str) -> Result<bool, String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
    )
    .bind(database)
    .fetch_one(conn)
    .await
    .map_err(|_| "database.query_failed: failed to read MySQL schemas".to_owned())?;
    Ok(count > 0)
}

pub async fn account_exists(conn: &mut MySqlConnection, user: &str) -> Result<bool, String> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host = '%'")
            .bind(user)
            .fetch_one(conn)
            .await
            .map_err(|_| "database.query_failed: failed to read MySQL user")?;
    Ok(count > 0)
}

pub async fn revoke_scope(
    conn: &mut MySqlConnection,
    owner: &str,
    scope: &str,
) -> Result<(), String> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mysql.db WHERE User = ? AND Host = '%' AND Db = ?",
    )
    .bind(owner)
    .bind(scope)
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to read MySQL scope")?;
    if count > 0 {
        exec(
            conn,
            format!("REVOKE ALL PRIVILEGES ON `{scope}`.* FROM '{owner}'@'%'"),
        )
        .await?;
    }
    Ok(())
}

pub fn grant_owner_sql(owner: &str, database: &str) -> String {
    let target = escape_grant_database(database);
    format!("GRANT ALL PRIVILEGES ON `{target}`.* TO '{owner}'@'%'")
}

/// Builds the single-statement-per-line `--init-file` SQL that resets MySQL's `root@%` and
/// `root@localhost` passwords to `password` while silencing query logging.
pub fn root_password_reset_sql(password: &str) -> Zeroizing<String> {
    let lit = Zeroizing::new(literal(password));
    let lit_str = lit.as_str();
    Zeroizing::new(format!(
        "SET SESSION sql_log_off = 1;\n\
         SET SESSION long_query_time = 31536000;\n\
         SET SESSION sql_mode = REPLACE(REPLACE(@@sql_mode, ',NO_BACKSLASH_ESCAPES', ''), 'NO_BACKSLASH_ESCAPES', '');\n\
         ALTER USER IF EXISTS 'root'@'%' IDENTIFIED WITH caching_sha2_password BY {lit_str};\n\
         ALTER USER IF EXISTS 'root'@'localhost' IDENTIFIED WITH caching_sha2_password BY {lit_str};\n\
         FLUSH PRIVILEGES;\n"
    ))
}

/// Reads `SELECT VERSION()` from the MySQL server over the admin session.
pub async fn server_version(admin: &session::Admin) -> Result<String, String> {
    let mut conn = admin.my_connect("mysql").await?;
    let version: Result<String, _> = sqlx::query_scalar("SELECT CAST(VERSION() AS CHAR)")
        .fetch_one(&mut conn)
        .await;
    let _ = conn.close().await;
    version.map_err(|_| "database.query_failed: reading MySQL version failed".to_owned())
}

pub fn grant_owner_prefix_sql(owner: &str, prefix: &str) -> String {
    let target = escape_grant_database(prefix);
    format!("GRANT ALL PRIVILEGES ON `{target}%`.* TO '{owner}'@'%'")
}

pub async fn create_async(
    admin: &session::Admin,
    database: &str,
    databases: &[&str],
    user: &str,
    password: &str,
    test_prefix: Option<&str>,
) -> Result<(), orbit_proto::ActionError> {
    let mut conn = admin.my_connect("mysql").await?;
    for db in databases {
        if schema_exists(&mut conn, db).await? && !database_granted(&mut conn, user, db).await? {
            return Err(super::create_conflict(db, user));
        }
    }
    quiet(&mut conn).await?;
    let credential = Zeroizing::new(literal(password));
    exec(
        &mut conn,
        format!(
            "CREATE USER IF NOT EXISTS '{user}'@'%' IDENTIFIED BY {}",
            credential.as_str()
        ),
    )
    .await?;
    for db in databases {
        // Grant first so a retry can identify any schema created before an interruption.
        exec(&mut conn, grant_owner_sql(user, db)).await?;
        exec(&mut conn, format!("CREATE DATABASE IF NOT EXISTS `{db}`")).await?;
    }
    if let Some(prefix) = test_prefix {
        exec(&mut conn, grant_owner_prefix_sql(user, prefix)).await?;
    }
    exec(
        &mut conn,
        format!(
            "ALTER USER '{user}'@'%' IDENTIFIED BY {} ACCOUNT UNLOCK",
            credential.as_str()
        ),
    )
    .await?;
    prove_login(admin, database, user, password)
        .await
        .map(drop)
        .map_err(Into::into)
}

pub(super) async fn prove_login(
    admin: &session::Admin,
    database: &str,
    username: &str,
    password: &str,
) -> Result<MySqlConnection, String> {
    let options = session::my_options(admin.address, admin.port, username, password, database);
    let mut conn = session::my_connect(&options)
        .await
        .map_err(|_| "database.owner_login_failed: MySQL login failed")?;
    let who: (String, Option<String>) =
        sqlx::query_as("SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR)")
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "database.owner_login_failed: MySQL identity query failed")?;
    if who.0 != format!("{username}@%") || who.1.as_deref() != Some(database) {
        return Err("database.owner_login_failed: MySQL login identity mismatch".into());
    }
    Ok(conn)
}

/// Applies exact read-only (`SELECT`) or read-write (`ALL PRIVILEGES`) grants for one MySQL user
/// on `database` (Orbit's `sql_user.rs::my_grants`).
async fn apply_grants(
    conn: &mut MySqlConnection,
    database: &str,
    user: &str,
    read_only: bool,
) -> Result<(), String> {
    let escaped = escape_grant_database(database);
    let account = format!("'{user}'@'%'");
    // Ensure a mysql.db grant row exists so REVOKE ALL PRIVILEGES succeeds cleanly.
    exec(conn, format!("GRANT SELECT ON `{escaped}`.* TO {account}")).await?;
    exec(
        conn,
        format!("REVOKE ALL PRIVILEGES ON `{escaped}`.* FROM {account}"),
    )
    .await?;
    let privilege = if read_only {
        "SELECT"
    } else {
        "ALL PRIVILEGES"
    };
    exec(
        conn,
        format!("GRANT {privilege} ON `{escaped}`.* TO {account}"),
    )
    .await
}

/// Sets exact grants and restores the previous recorded user if a rotation fails.
pub async fn user_create_async(
    admin: &session::Admin,
    spec: &UserSpec<'_>,
    password: &str,
) -> Result<(), String> {
    let user = spec.user;
    let account = format!("'{user}'@'%'");
    let mut conn = admin.my_connect("mysql").await?;
    quiet(&mut conn).await?;
    let prior = if let Some(read_only) = spec.recorded_read_only {
        let stored: Option<(String, String)> = sqlx::query_as(
            "SELECT CAST(plugin AS CHAR), CAST(authentication_string AS CHAR) FROM mysql.user WHERE User = ? AND Host = '%'",
        ).bind(user).fetch_optional(&mut conn).await
            .map_err(|_| "database.query_failed: failed to read MySQL user for rotation")?;
        stored.map(|(plugin, verifier)| (plugin, Zeroizing::new(verifier), read_only))
    } else {
        None
    };
    let credential = Zeroizing::new(literal(password));
    let update = async {
        exec(
            &mut conn,
            format!(
                "CREATE USER IF NOT EXISTS {account} IDENTIFIED BY {} ACCOUNT LOCK",
                credential.as_str()
            ),
        )
        .await?;
        apply_grants(&mut conn, spec.database, user, spec.effective_read_only()).await?;
        exec(
            &mut conn,
            format!(
                "ALTER USER {account} IDENTIFIED BY {} ACCOUNT UNLOCK",
                credential.as_str()
            ),
        )
        .await?;
        prove_login(admin, spec.database, user, password)
            .await
            .map(drop)
            .map_err(|_| "database.user_login_failed: MySQL user login failed".to_owned())
    }
    .await;
    if update.is_err()
        && let Some((plugin, verifier, read_only)) = prior
    {
        if !matches!(
            plugin.as_str(),
            "caching_sha2_password" | "mysql_native_password" | "sha256_password"
        ) {
            return Err("database.user_restore_failed: unsupported MySQL password plugin".into());
        }
        let verifier = Zeroizing::new(literal(&verifier));
        exec(
            &mut conn,
            format!(
                "ALTER USER {account} IDENTIFIED WITH {plugin} AS {}",
                verifier.as_str()
            ),
        )
        .await?;
        apply_grants(&mut conn, spec.database, user, read_only).await?;
    }
    update
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_database_escapes_wildcards_only() {
        assert_eq!(escape_grant_database("shop_dev"), r"shop\_dev");
        assert_eq!(escape_grant_database("a_b%c"), r"a\_b\%c");
        assert_eq!(escape_grant_database("plain"), "plain");
    }

    #[test]
    fn literal_escapes_quotes_and_backslashes() {
        assert_eq!(literal("plain"), "'plain'");
        assert_eq!(literal(r"a'b\c"), r"'a''b\\c'");
    }

    #[test]
    fn reserved_and_system_names_match_orbit() {
        assert!(reserved_owner("root"));
        assert!(reserved_owner("mysql.sys"));
        assert!(reserved_owner("public"));
        assert!(!reserved_owner("shop"));
        assert!(reserved_user("mariadb"));
        assert!(reserved_user("sys"));
        assert!(system_database("information_schema"));
        assert!(system_database("performance_schema"));
        assert!(system_database("mysql"));
        assert!(system_database("sys"));
        assert!(!system_database("shop"));
    }

    #[test]
    fn root_password_reset_sql_escapes_password_and_stays_single_statement_per_line() {
        let sql = root_password_reset_sql(r"a'b\c");
        let lines: Vec<&str> = sql.lines().collect();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().all(|line| line.ends_with(';')));
        assert!(lines[3].contains(
            r"ALTER USER IF EXISTS 'root'@'%' IDENTIFIED WITH caching_sha2_password BY 'a''b\\c';"
        ));
        assert!(lines[4].contains(r"ALTER USER IF EXISTS 'root'@'localhost' IDENTIFIED WITH caching_sha2_password BY 'a''b\\c';"));
    }
}
