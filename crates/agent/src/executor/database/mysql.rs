//! MySQL 8.4 actions over sqlx: admin login and version check, attempt-tagged database and owner
//! creation, and scoped user creation with exact grants and attestation.
//!
//! Ported from Orbit's `apps/agent/crates/host/src/{sql_create,sql_user,mysql}.rs` on
//! `feat/gateway-rust-migration`.

use serde_json::json;
use sqlx::mysql::MySqlConnection;
use sqlx::{AssertSqlSafe, Connection as _};
use zeroize::Zeroizing;

use super::super::process;
use super::super::roles::database;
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

async fn exec(conn: &mut MySqlConnection, sql: String) -> Result<(), String> {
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

struct OwnerRow {
    tag: Option<String>,
    open: bool,
    credential: bool,
    plain: bool,
}

async fn read_owner(conn: &mut MySqlConnection, owner: &str) -> Result<Option<OwnerRow>, String> {
    let row: Option<(Option<String>, i64, i64, i64)> = sqlx::query_as(
        "SELECT JSON_UNQUOTE(JSON_EXTRACT(a.ATTRIBUTE, '$.attempt')) AS tag, \
                CAST(u.account_locked = 'N' AS SIGNED) AS open, \
                CAST(u.authentication_string <> '' AS SIGNED) AS credential, \
                CAST(u.Repl_slave_priv = 'N' AS SIGNED) AS plain \
         FROM mysql.user u \
         LEFT JOIN information_schema.USER_ATTRIBUTES a \
           ON BINARY a.USER = BINARY u.User AND a.HOST = u.Host \
         WHERE u.User = ? AND u.Host = '%'",
    )
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|_| "database.query_failed: failed to read MySQL owner account".to_owned())?;
    let Some((tag, open, credential, plain)) = row else {
        return Ok(None);
    };
    let elevated = super::privilege::my_elevated(conn, owner).await?;
    Ok(Some(OwnerRow {
        tag,
        open: open == 1,
        credential: credential == 1,
        plain: plain == 1 && !elevated,
    }))
}

/// Account starts locked with its attempt attribute; opens only after its credential reads back.
pub fn create_user_sql(owner: &str, attempt: &str, password: &str) -> String {
    format!(
        "CREATE USER '{owner}'@'%' IDENTIFIED BY {} ACCOUNT LOCK ATTRIBUTE '{{\"attempt\":\"{attempt}\"}}'",
        literal(password)
    )
}

pub fn alter_locked_sql(owner: &str, password: &str) -> String {
    format!(
        "ALTER USER '{owner}'@'%' IDENTIFIED BY {} ACCOUNT LOCK",
        literal(password)
    )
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

const RESET_ROOT_SCRIPT: &str = "\
umask 077
init=/tmp/orbit-init.sql
pidfile=/tmp/orbit-reset.pid
sock=/tmp/orbit-reset.sock
cleanup() {
  rm -f \"$init\"
  if [ -f \"$pidfile\" ]; then
    pid=$(cat \"$pidfile\" 2>/dev/null || true)
    if [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null; then
      kill -TERM \"$pid\" 2>/dev/null || true
      i=0
      while [ \"$i\" -lt 120 ] && kill -0 \"$pid\" 2>/dev/null; do
        sleep 0.25
        i=$((i + 1))
      done
    fi
  fi
  rm -f \"$pidfile\" \"$sock\"
}
trap cleanup EXIT
cat > \"$init\"
chown mysql:mysql \"$init\"
mysqld --user=mysql --datadir=/var/lib/mysql --skip-networking --init-file=\"$init\" --daemonize --pid-file=\"$pidfile\" --socket=\"$sock\"
";

/// Resets MySQL's `root` password on an existing data volume through a one-shot `--skip-networking`
/// `--init-file` container whose SQL arrives only on stdin (never in container env, command args,
/// host files, or error output). The server container must be stopped/removed first so InnoDB is
/// not holding the volume lock.
pub fn reset_root_password(server: &database::Server, password: &str) -> Result<(), String> {
    let reset_name = format!("{}-reset", server.container);
    let _ = orbit_docker::container_ensure(&json!({
        "name": reset_name,
        "state": "absent",
        "force": true,
        "timeout_seconds": 60,
    }));
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = orbit_docker::container_ensure(&json!({
                "name": self.0,
                "state": "absent",
                "force": true,
                "timeout_seconds": 60,
            }));
        }
    }
    let _cleanup = Cleanup(reset_name.clone());
    let sql = root_password_reset_sql(password);
    let mount_arg = format!("type=volume,source={},target=/var/lib/mysql", server.volume);
    // MySQL stderr may reference the SQL input, so keep raw command output out of the error.
    process::run(
        &[
            "docker",
            "run",
            "--rm",
            "-i",
            "--name",
            &reset_name,
            "--mount",
            &mount_arg,
            "--entrypoint",
            "sh",
            &server.image,
            "-eu",
            "-c",
            RESET_ROOT_SCRIPT,
        ],
        sql.as_bytes(),
        &[],
    )
    .map(drop)
    .map_err(|_| {
        "database.server_password_failed: the MySQL admin password could not be set".to_owned()
    })
}

/// Ensures MySQL's admin password matches after container start. If `check` already succeeds (e.g.
/// right after first start or an idempotent converge), does nothing and answers `Ok(false)`. When
/// `check` fails (such as a same-slug re-create onto a kept volume with a new Gateway password),
/// removes the running container, resets the root password on the volume, restarts the clean
/// container, waits for readiness, and answers `Ok(true)`.
pub fn ensure_admin_password(
    check: impl Fn() -> Result<(), String>,
    remove: impl FnOnce() -> Result<(), String>,
    reset: impl FnOnce() -> Result<(), String>,
    run: impl FnOnce() -> Result<(), String>,
    ready: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    if check().is_ok() {
        return Ok(false);
    }
    remove()?;
    reset()?;
    run()?;
    ready()?;
    Ok(true)
}

/// Proves that the MySQL server refuses a wrong root password, accepts the admin password over
/// TLS, and reports the expected release prefix (`tag.`).
pub async fn check_admin_login(admin: &session::Admin) -> Result<(), String> {
    let probe = session::probe_password()?;
    if probe.as_str() == admin.password() {
        return Err("database.server_login_failed: probe matched admin password".into());
    }
    let bad = session::my_options(admin.address, admin.port, "root", &probe, "mysql");
    match session::connect_within(&bad).await {
        Ok(conn) => {
            let _ = conn.close().await;
            return Err("database.server_login_failed: server accepted a wrong password".into());
        }
        Err(err) if !session::auth_refused(&err) => {
            return Err("database.server_login_failed: admin login probe failed".into());
        }
        Err(_) => {}
    }
    let mut conn = admin
        .my_connect("mysql")
        .await
        .map_err(|e| format!("database.server_login_failed: {e}"))?;
    let who: Result<(String, Option<String>), _> =
        sqlx::query_as("SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR)")
            .fetch_one(&mut conn)
            .await;
    let _ = conn.close().await;
    let (user, db) =
        who.map_err(|_| "database.server_login_failed: admin identity query failed".to_owned())?;
    let name = user.split_once('@').map_or("", |(n, _)| n);
    if name != "root" || db.as_deref() != Some("mysql") {
        return Err("database.server_login_failed: admin identity mismatch".into());
    }
    Ok(())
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

/// Creates an attempt-tagged (or adopted) MySQL owner account and its databases, grants `ALL PRIVILEGES`
/// on each escaped database (and optional test prefix), and verifies TCP owner login.
#[expect(
    clippy::too_many_arguments,
    reason = "Carries the full MySQL create specification including optional test pool"
)]
pub async fn create_async(
    admin: &session::Admin,
    database: &str,
    databases: &[&str],
    user: &str,
    password: &str,
    attempt: &str,
    adopt_owner: bool,
    test_prefix: Option<&str>,
) -> Result<(), String> {
    let mut conn = admin.my_connect("mysql").await?;
    let work = async {
        quiet(&mut conn).await?;
        if user_elsewhere(&mut conn, user).await? {
            return Err(super::create_conflict(database, user));
        }
        // Every refusal of a foreign name comes before the first change, so a `database.name_conflict` leaves the
        // server as it was and the Gateway gives the record back.
        let owner = read_owner(&mut conn, user).await?;
        if owner.as_ref().is_some_and(|found| {
            !(found.plain && (adopt_owner || found.tag.as_deref() == Some(attempt)))
        }) {
            return Err(super::create_conflict(database, user));
        }
        for db in databases {
            if schema_exists(&mut conn, db).await? && !database_granted(&mut conn, user, db).await?
            {
                return Err(super::create_conflict(db, user));
            }
        }
        if let Some(prefix) = test_prefix {
            let like_pat = format!("{}%", escape_grant_database(prefix));
            let existing: Vec<String> = sqlx::query_scalar(
                "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME LIKE ?",
            )
            .bind(&like_pat)
            .fetch_all(&mut conn)
            .await
            .map_err(|_| "database.query_failed: failed to inspect MySQL test prefix".to_owned())?;
            for found in existing {
                if !databases.contains(&found.as_str()) {
                    return Err(super::create_conflict(&found, user));
                }
            }
        }
        let mut keep_open = false;
        match owner {
            None => exec(&mut conn, create_user_sql(user, attempt, password)).await?,
            Some(found) if adopt_owner && found.plain => {
                if found.open {
                    exec(
                        &mut conn,
                        format!(
                            "ALTER USER '{user}'@'%' IDENTIFIED BY {}",
                            literal(password)
                        ),
                    )
                    .await?;
                    keep_open = true;
                } else {
                    exec(&mut conn, alter_locked_sql(user, password)).await?;
                }
            }
            // Checked above: this attempt tagged the plain owner.
            Some(found) => {
                if !(found.open && found.credential) {
                    exec(&mut conn, alter_locked_sql(user, password)).await?;
                }
            }
        }
        if !keep_open {
            let locked = read_owner(&mut conn, user).await?;
            if !locked.is_some_and(|a| {
                a.credential && a.plain && (adopt_owner || a.tag.as_deref() == Some(attempt))
            }) {
                return Err("database.query_failed: MySQL owner credential did not install".into());
            }
            exec(&mut conn, format!("ALTER USER '{user}'@'%' ACCOUNT UNLOCK")).await?;
        }

        for db in databases {
            exec(&mut conn, grant_owner_sql(user, db)).await?;
        }
        if let Some(prefix) = test_prefix {
            exec(&mut conn, grant_owner_prefix_sql(user, prefix)).await?;
        }
        for db in databases {
            exec(&mut conn, format!("CREATE DATABASE IF NOT EXISTS `{db}`")).await?;
            if !schema_exists(&mut conn, db).await?
                || !database_granted(&mut conn, user, db).await?
            {
                return Err(
                    "database.query_failed: MySQL database or owner grant did not apply".into(),
                );
            }
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    work?;

    // Prove wrong password is refused and owner logs in over TCP with its credential.
    let probe = session::probe_password()?;
    if probe.as_str() == password {
        return Err("database.owner_login_failed: probe matched owner password".into());
    }
    match session::connect_within(&session::my_options(
        admin.address,
        admin.port,
        user,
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
    let owner_opts = session::my_options(admin.address, admin.port, user, password, database);
    let mut owner_conn = session::my_connect(&owner_opts).await?;
    let who: Result<(String, Option<String>), _> =
        sqlx::query_as("SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR)")
            .fetch_one(&mut owner_conn)
            .await;
    let _ = owner_conn.close().await;
    let (found_user, found_db) =
        who.map_err(|_| "database.owner_login_failed: owner identity query failed".to_owned())?;
    if found_user != format!("{user}@%") || found_db.as_deref() != Some(database) {
        return Err(format!(
            "database.owner_login_failed: login check answered {found_user:?}"
        ));
    }
    Ok(())
}

/// Whether an existing MySQL user account may be claimed or rotated by this `database_user.create`
/// operation (ported from Orbit `apps/agent/crates/host/src/sql_user.rs:190-221`):
/// - Must be a plain user (`plain`) with a supported password plugin.
/// - Allowed if its `USER_ATTRIBUTES.ATTRIBUTE` carries this exact `attempt` (so a retry of a new
///   user created with `ACCOUNT LOCK` before `UNLOCK` succeeds), OR if it is already recorded by
///   Orbit (`known`) and currently unlocked (`open`).
pub fn my_role_allowed(
    known: bool,
    attempt: &str,
    tag: Option<&str>,
    plugin: &str,
    open: bool,
    plain: bool,
) -> bool {
    plain
        && matches!(
            plugin,
            "caching_sha2_password" | "mysql_native_password" | "sha256_password"
        )
        && (tag == Some(attempt) || (known && open))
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

/// Restores both the prior credential verifier and prior grants when a known-user rotation fails
/// after `apply_grants` (ported from Orbit `sql_user.rs:537-554`).
fn rollback_statements(
    account: &str,
    plugin: &str,
    prior_auth: &str,
    database: &str,
    prior_read_only: bool,
) -> (String, bool) {
    let restore_auth = format!(
        "ALTER USER {account} IDENTIFIED WITH {plugin} AS {}",
        literal(prior_auth)
    );
    let _ = database;
    (restore_auth, prior_read_only)
}

/// Creates or updates a scoped MySQL user login, checks ownership against foreign accounts via
/// `ATTRIBUTE '{"attempt":...}'`, applies exact grants, and attests login and `SHOW GRANTS` over
/// TCP. On rotation failure after `apply_grants`, restores both `authentication_string` and the
/// prior recorded grants (ported from Orbit `sql_user.rs:160-221, 482-557`).
pub async fn user_create_async(
    admin: &session::Admin,
    spec: &UserSpec<'_>,
    password: &str,
) -> Result<(), String> {
    if spec.replication {
        return Err(
            "database.driver_unsupported: Replication users require a PostgreSQL Database server."
                .into(),
        );
    }
    let user = spec.user;
    let account = format!("'{user}'@'%'");
    let mut conn = admin.my_connect("mysql").await?;

    let ensure = async {
        quiet(&mut conn).await?;
        if user_elsewhere(&mut conn, user).await? {
            return Err(format!(
                "database.name_conflict: the server already holds a login named {user}"
            ));
        }
        let existing: Option<(Option<String>, String, i64, i64)> = sqlx::query_as(
            "SELECT JSON_UNQUOTE(JSON_EXTRACT(a.ATTRIBUTE, '$.attempt')) AS tag, \
                    u.plugin, \
                    CAST(u.account_locked = 'N' AS SIGNED) AS open, \
                    CAST(u.Super_priv = 'N' AND u.Create_user_priv = 'N' AND u.Grant_priv = 'N' AND u.Repl_slave_priv = 'N' AS SIGNED) AS plain \
             FROM mysql.user u \
             LEFT JOIN information_schema.USER_ATTRIBUTES a \
               ON BINARY a.USER = BINARY u.User AND a.HOST = u.Host \
             WHERE u.User = ? AND u.Host = '%'",
        )
        .bind(user)
        .fetch_optional(&mut conn)
        .await
        .map_err(|_| "database.query_failed: failed to inspect MySQL user".to_owned())?;
        // Orbit's one privilege rule (global and dynamic privileges, grant option, roles), before anything changes.
        let existing = match existing {
            Some((tag, plugin, open, plain)) => {
                let elevated = super::privilege::my_elevated(&mut conn, user).await?;
                Some((tag, plugin, open, i64::from(plain == 1 && !elevated)))
            }
            None => None,
        };

        let rollback: Option<(String, Zeroizing<String>, bool)> = if let Some((
            tag,
            plugin,
            open,
            plain,
        )) = &existing
        {
            if !my_role_allowed(
                spec.known,
                spec.attempt,
                tag.as_deref(),
                plugin,
                *open == 1,
                *plain == 1,
            ) {
                return Err(format!(
                    "database.name_conflict: the server already holds a login named {user}"
                ));
            }
            let stored = if let Some(prior_read_only) = spec.recorded_read_only.filter(|_| spec.known)
            {
                let auth: String = sqlx::query_scalar(
                    "SELECT CAST(authentication_string AS CHAR) FROM mysql.user WHERE User = ? AND Host = '%'",
                )
                .bind(user)
                .fetch_one(&mut conn)
                .await
                .map_err(|_| "database.query_failed: failed to read stored credential".to_owned())?;
                Some((plugin.clone(), Zeroizing::new(auth), prior_read_only))
            } else {
                None
            };
            exec(
                &mut conn,
                format!(
                    "ALTER USER {account} IDENTIFIED WITH {plugin} BY {}",
                    literal(password)
                ),
            )
            .await?;
            stored
        } else {
            exec(&mut conn, create_user_sql(user, spec.attempt, password)).await?;
            None
        };

        let finish = async {
            apply_grants(&mut conn, spec.database, user, spec.effective_read_only()).await?;
            if existing.as_ref().is_none_or(|(_, _, open, _)| *open == 0) {
                exec(&mut conn, format!("ALTER USER {account} ACCOUNT UNLOCK")).await?;
            }
            attest_user(admin, spec, password).await
        }
        .await;

        if let Err(err) = finish {
            if let Some((plugin, prior_auth, prior_read_only)) = rollback {
                let (restore_auth, prior_ro) = rollback_statements(
                    &account,
                    &plugin,
                    &prior_auth,
                    spec.database,
                    prior_read_only,
                );
                let _ = exec(&mut conn, restore_auth).await;
                let _ = apply_grants(&mut conn, spec.database, user, prior_ro).await;
            }
            return Err(err);
        }
        Ok::<_, String>(())
    }
    .await;
    let _ = conn.close().await;
    ensure
}

async fn attest_user(
    admin: &session::Admin,
    spec: &UserSpec<'_>,
    password: &str,
) -> Result<(), String> {
    let fail = || {
        format!(
            "database.user_login_failed: login or grants check for {} failed",
            spec.user
        )
    };
    let probe = session::probe_password()?;
    if probe.as_str() == password {
        return Err(fail());
    }
    match session::connect_within(&session::my_options(
        admin.address,
        admin.port,
        spec.user,
        &probe,
        spec.database,
    ))
    .await
    {
        Err(err) if session::auth_refused(&err) => {}
        Ok(c) => {
            let _ = c.close().await;
            return Err(fail());
        }
        Err(_) => return Err(fail()),
    }
    let opts = session::my_options(
        admin.address,
        admin.port,
        spec.user,
        password,
        spec.database,
    );
    let mut user_conn = session::my_connect(&opts).await.map_err(|_| fail())?;
    let check = async {
        let identity: (String, Option<String>) =
            sqlx::query_as("SELECT CAST(CURRENT_USER() AS CHAR), CAST(DATABASE() AS CHAR)")
                .fetch_one(&mut user_conn)
                .await
                .map_err(|_| fail())?;
        let grants: Vec<String> = sqlx::query_scalar("SHOW GRANTS")
            .fetch_all(&mut user_conn)
            .await
            .map_err(|_| fail())?;
        let account = format!("`{}`@`%`", spec.user);
        let expected = if spec.effective_read_only() {
            "SELECT"
        } else {
            "ALL PRIVILEGES"
        };
        let escaped = escape_grant_database(spec.database);
        let ok = identity == (format!("{}@%", spec.user), Some(spec.database.to_owned()))
            && grants.len() == 2
            && grants.contains(&format!("GRANT USAGE ON *.* TO {account}"))
            && grants.contains(&format!("GRANT {expected} ON `{escaped}`.* TO {account}"));
        if ok { Ok(()) } else { Err(fail()) }
    }
    .await;
    let _ = user_conn.close().await;
    check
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
    fn create_and_grant_sql_follow_orbit() {
        let attempt = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            create_user_sql("shop", attempt, "p'w"),
            "CREATE USER 'shop'@'%' IDENTIFIED BY 'p''w' ACCOUNT LOCK ATTRIBUTE '{\"attempt\":\"0123456789abcdef0123456789abcdef\"}'"
        );
        assert_eq!(
            grant_owner_sql("shop_dev", "shop_dev"),
            r"GRANT ALL PRIVILEGES ON `shop\_dev`.* TO 'shop_dev'@'%'"
        );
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

    #[test]
    fn ensure_admin_password_resets_and_restarts_only_when_login_fails() {
        use std::cell::RefCell;

        let calls = RefCell::new(Vec::new());
        let changed = ensure_admin_password(
            || Ok(()),
            || {
                calls.borrow_mut().push("remove");
                Ok(())
            },
            || {
                calls.borrow_mut().push("reset");
                Ok(())
            },
            || {
                calls.borrow_mut().push("run");
                Ok(())
            },
            || {
                calls.borrow_mut().push("ready");
                Ok(())
            },
        )
        .unwrap();
        assert!(!changed);
        assert!(calls.borrow().is_empty());

        let reset_calls = RefCell::new(Vec::new());
        let changed = ensure_admin_password(
            || Err("database.server_login_failed: wrong password".into()),
            || {
                reset_calls.borrow_mut().push("remove");
                Ok(())
            },
            || {
                reset_calls.borrow_mut().push("reset");
                Ok(())
            },
            || {
                reset_calls.borrow_mut().push("run");
                Ok(())
            },
            || {
                reset_calls.borrow_mut().push("ready");
                Ok(())
            },
        )
        .unwrap();
        assert!(changed);
        assert_eq!(*reset_calls.borrow(), ["remove", "reset", "run", "ready"]);

        // Reset failure stops before restarting the container.
        let fail_calls = RefCell::new(Vec::new());
        let err = ensure_admin_password(
            || Err("database.server_login_failed: wrong password".into()),
            || {
                fail_calls.borrow_mut().push("remove");
                Ok(())
            },
            || {
                fail_calls.borrow_mut().push("reset");
                Err("database.server_password_failed: failed".into())
            },
            || {
                fail_calls.borrow_mut().push("run");
                Ok(())
            },
            || {
                fail_calls.borrow_mut().push("ready");
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.starts_with("database.server_password_failed"));
        assert_eq!(*fail_calls.borrow(), ["remove", "reset"]);
    }

    #[test]
    fn my_role_allowed_matches_attempt_on_locked_retry_and_refuses_foreign_accounts() {
        let attempt = "0123456789abcdef0123456789abcdef";
        // Locked user created by THIS attempt before UNLOCK is retriable (does not wedge!).
        assert!(my_role_allowed(
            false,
            attempt,
            Some(attempt),
            "caching_sha2_password",
            false,
            true
        ));
        // Foreign untagged or different-attempt user is refused even if unlocked.
        assert!(!my_role_allowed(
            false,
            attempt,
            None,
            "caching_sha2_password",
            true,
            true
        ));
        assert!(!my_role_allowed(
            false,
            attempt,
            Some("fedcba9876543210fedcba9876543210"),
            "caching_sha2_password",
            false,
            true
        ));
        // Known recorded open user is allowed for rotation; locked unknown-tag user is refused.
        assert!(my_role_allowed(
            true,
            attempt,
            None,
            "caching_sha2_password",
            true,
            true
        ));
        assert!(!my_role_allowed(
            true,
            attempt,
            None,
            "caching_sha2_password",
            false,
            true
        ));
        // Elevated or unsupported plugin is always refused.
        assert!(!my_role_allowed(
            true,
            attempt,
            Some(attempt),
            "caching_sha2_password",
            true,
            false
        ));
        assert!(!my_role_allowed(
            true,
            attempt,
            Some(attempt),
            "auth_socket",
            true,
            true
        ));
    }

    #[test]
    fn rollback_statements_preserve_prior_auth_and_prior_read_only_grants() {
        let (auth_sql, prior_ro) = rollback_statements(
            "'reader'@'%'",
            "caching_sha2_password",
            "$A$005$hash",
            "shop_app",
            true,
        );
        assert_eq!(
            auth_sql,
            "ALTER USER 'reader'@'%' IDENTIFIED WITH caching_sha2_password AS '$A$005$hash'"
        );
        assert!(prior_ro);
    }
}
