//! Orbit's one rule for a login it may own: no privilege beyond its own databases. `database.import` proves it from the
//! owner's own session (`import.rs`, ported from Orbit `sql_load.rs`) through [`my_session_elevated`] and
//! [`pg_elevated!`] over `pg_roles`; `database.create`, `database.register`, `database.destroy` and
//! `database_user.create` read the same rule through the admin session here.
//!
//! - PostgreSQL: no `SUPERUSER`, `CREATEDB`, `CREATEROLE` or `BYPASSRLS` attribute, and no membership in any role. A
//!   membership counts whatever the role is: `pg_execute_server_program`, `pg_read_server_files`,
//!   `pg_write_server_files`, `pg_read_all_data`, `pg_write_all_data` and any role holding an attribute all reach
//!   beyond the login's databases. Callers decide about `REPLICATION` (a replication user has it on purpose).
//! - MySQL: no global privilege besides `USAGE` (static `mysql.user` privileges and dynamic ones such as
//!   `SYSTEM_USER` or `ROLE_ADMIN`), no global grant option (`Grant_priv`, which `GRANT USAGE ON *.* ... WITH GRANT
//!   OPTION` sets alone), and no granted or default role.

use sqlx::MySqlConnection;

/// SQL boolean over `pg_catalog.pg_authid r` (admin) or `pg_catalog.pg_roles r` (the login's own session): the role holds an elevated attribute or belongs to any role. A macro, so
/// constant queries can `concat!` it.
macro_rules! pg_elevated {
    () => {
        "(r.rolsuper OR r.rolcreatedb OR r.rolcreaterole OR r.rolbypassrls \
         OR EXISTS (SELECT FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid))"
    };
}
pub(super) use pg_elevated;

/// [`pg_elevated!`] as a constant.
pub(super) const PG_ELEVATED: &str = pg_elevated!();

/// Global privileges, grant option and roles of `'<user>'@'%'`, as the admin reads them.
const MY_GLOBAL_SQL: &str = "SELECT \
     (SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = ? \
        AND (PRIVILEGE_TYPE <> 'USAGE' OR IS_GRANTABLE = 'YES')) \
     + (SELECT COUNT(*) FROM mysql.user WHERE User = ? AND Host = '%' AND Grant_priv = 'Y') \
     + (SELECT COUNT(*) FROM mysql.global_grants WHERE USER = ? AND HOST = '%') \
     + (SELECT COUNT(*) FROM mysql.role_edges WHERE TO_USER = ? AND TO_HOST = '%') \
     + (SELECT COUNT(*) FROM mysql.default_roles WHERE USER = ? AND HOST = '%')";

/// Whether the MySQL account `'<user>'@'%'` holds any global privilege besides `USAGE`, the global grant option or any
/// role.
pub(super) async fn my_elevated(conn: &mut MySqlConnection, user: &str) -> Result<bool, String> {
    let grantee = format!("'{user}'@'%'");
    let wide: i64 = sqlx::query_scalar(MY_GLOBAL_SQL)
        .bind(&grantee)
        .bind(user)
        .bind(user)
        .bind(user)
        .bind(user)
        .fetch_one(conn)
        .await
        .map_err(|_| {
            "database.query_failed: failed to inspect MySQL global privileges".to_owned()
        })?;
    Ok(wide != 0)
}

/// The same global rule, as the account's own session sees itself: an account reads its own rows in
/// `USER_PRIVILEGES` (static and dynamic privileges, with `IS_GRANTABLE` for the grant option, also on `USAGE`) and
/// its granted roles in `APPLICABLE_ROLES`, but not `mysql.*`.
const MY_SESSION_SQL: &str = "SELECT \
     (SELECT COUNT(*) FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = ? \
        AND (PRIVILEGE_TYPE <> 'USAGE' OR IS_GRANTABLE = 'YES')) \
     + (SELECT COUNT(*) FROM information_schema.APPLICABLE_ROLES)";

/// Whether the session's own account `'<user>'@'%'` holds any global privilege besides `USAGE`, the global grant
/// option or any role. `None` when the session cannot read its privileges.
pub(super) async fn my_session_elevated(conn: &mut MySqlConnection, user: &str) -> Option<bool> {
    let wide: i64 = sqlx::query_scalar(MY_SESSION_SQL)
        .bind(format!("'{user}'@'%'"))
        .fetch_one(conn)
        .await
        .ok()?;
    Some(wide != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_counts_every_membership_global_privilege_and_grant_option() {
        // Any membership, not only one in a role with an attribute.
        assert!(PG_ELEVATED.contains("FROM pg_catalog.pg_auth_members m WHERE m.member = r.oid)"));
        assert!(
            !PG_ELEVATED.contains("rolreplication"),
            "replication is the caller's choice"
        );
        for source in [
            "information_schema.USER_PRIVILEGES",
            "PRIVILEGE_TYPE <> 'USAGE' OR IS_GRANTABLE = 'YES'",
            "Grant_priv = 'Y'",
            "mysql.global_grants",
            "mysql.role_edges",
            "mysql.default_roles",
        ] {
            assert!(MY_GLOBAL_SQL.contains(source), "{source}");
        }
        for source in [
            "information_schema.USER_PRIVILEGES WHERE GRANTEE = ?",
            "PRIVILEGE_TYPE <> 'USAGE' OR IS_GRANTABLE = 'YES'",
            "information_schema.APPLICABLE_ROLES",
        ] {
            assert!(MY_SESSION_SQL.contains(source), "{source}");
        }
    }
}
