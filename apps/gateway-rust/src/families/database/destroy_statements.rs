use std::fmt::Write as _;

use serde::Serialize;

#[derive(Default, Serialize)]
pub(super) struct Statements {
    fence: String,
    drop: String,
    gone: String,
    restore: String,
}

pub(super) fn render(driver: &str, databases: &[String], users: &[String]) -> Option<Statements> {
    if driver == "redis" {
        if users
            .iter()
            .any(|name| !(1..=128).contains(&name.len()) || name.bytes().any(|b| b <= b' '))
        {
            return None;
        }
        let mut statements = Statements::default();
        for user in users {
            let _ = writeln!(statements.drop, "ACL DELUSER {user}");
            let _ = writeln!(statements.gone, "ACL GETUSER {user}");
        }
        statements.drop.push_str("ACL SAVE\n");
        return Some(statements);
    }
    if databases.iter().chain(users).any(|name| {
        !(1..=64).contains(&name.len())
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }) {
        return None;
    }
    match driver {
        "pgsql" => Some(postgres(databases, users)),
        "mysql" => Some(mysql(databases, users)),
        _ => None,
    }
}

fn list(names: &[String], suffix: &str) -> String {
    if names.is_empty() {
        return "NULL".to_owned();
    }
    names
        .iter()
        .map(|name| format!("'{name}{suffix}'"))
        .collect::<Vec<_>>()
        .join(",")
}

fn postgres(databases: &[String], users: &[String]) -> Statements {
    let names = list(databases, "");
    let roles = list(users, "");
    let blockers = format!(
        "SELECT datname::text FROM pg_stat_activity WHERE datname IN ({names}) \
         UNION ALL SELECT database::text FROM pg_replication_slots WHERE database IN ({names}) \
         UNION ALL SELECT database::text FROM pg_prepared_xacts WHERE database IN ({names}) \
         UNION ALL SELECT d.datname::text FROM pg_subscription s JOIN pg_database d ON d.oid=s.subdbid WHERE d.datname IN ({names}) \
         UNION ALL SELECT r.rolname::text FROM pg_shdepend dep JOIN pg_roles r ON dep.refclassid='pg_authid'::regclass AND dep.refobjid=r.oid \
         LEFT JOIN pg_database d ON d.oid=dep.dbid LEFT JOIN pg_database owned ON dep.dbid=0 AND dep.classid='pg_database'::regclass AND dep.objid=owned.oid \
         WHERE r.rolname IN ({roles}) AND (dep.dbid<>0 AND d.datname NOT IN ({names}) OR dep.dbid=0 AND (owned.oid IS NULL OR owned.datname NOT IN ({names})))"
    );
    let journal = "orbit_admin.database_removal_fences";
    let mut fence = format!(
        "BEGIN;\nCREATE SCHEMA IF NOT EXISTS orbit_admin;\nCREATE TABLE IF NOT EXISTS {journal} (oid oid PRIMARY KEY, datname name NOT NULL, allow_connections boolean NOT NULL);\n\
         INSERT INTO {journal} SELECT oid, datname, datallowconn FROM pg_database WHERE datname IN ({names}) ON CONFLICT (oid) DO NOTHING;\n"
    );
    let mut drop = format!(
        "SELECT 'database.in_use' WHERE EXISTS ({blockers});\n\
         DO $orbit$ BEGIN IF EXISTS ({blockers}) THEN RAISE EXCEPTION 'database.in_use'; END IF; END $orbit$;\n"
    );
    for name in databases {
        let _ = writeln!(
            fence,
            "SELECT 'ALTER DATABASE \"{name}\" ALLOW_CONNECTIONS false' WHERE EXISTS (SELECT FROM pg_database WHERE datname='{name}')\\gexec"
        );
        let _ = writeln!(drop, "DROP DATABASE IF EXISTS \"{name}\";");
    }
    fence.push_str("COMMIT;\n");
    for name in users {
        let _ = writeln!(drop, "DROP ROLE IF EXISTS \"{name}\";");
    }
    let clear = format!("DELETE FROM {journal} WHERE datname IN ({names});\n");
    drop.push_str(&clear);
    Statements {
        fence,
        drop,
        restore: format!(
            "SELECT format('ALTER DATABASE %I ALLOW_CONNECTIONS %s', d.datname, CASE WHEN j.allow_connections THEN 'true' ELSE 'false' END) FROM {journal} j JOIN pg_database d ON d.oid=j.oid WHERE j.datname IN ({names})\\gexec\n{clear}"
        ),
        gone: format!(
            "DO $orbit$ BEGIN IF EXISTS (SELECT datname FROM pg_database WHERE datname IN ({names}) UNION ALL SELECT rolname FROM pg_roles WHERE rolname IN ({roles})) THEN RAISE EXCEPTION 'database.destroy_incomplete'; END IF; END $orbit$;\n"
        ),
    }
}

fn mysql(databases: &[String], users: &[String]) -> Statements {
    let names = list(databases, "");
    let roles = list(users, "");
    let definers = list(users, "@%");
    let blockers = format!(
        "SELECT DB FROM information_schema.PROCESSLIST WHERE DB IN ({names}) AND ID<>CONNECTION_ID() \
         UNION ALL SELECT locks.OBJECT_SCHEMA FROM performance_schema.metadata_locks locks LEFT JOIN performance_schema.threads threads ON threads.THREAD_ID=locks.OWNER_THREAD_ID WHERE locks.OBJECT_SCHEMA IN ({names}) AND (threads.PROCESSLIST_ID IS NULL OR threads.PROCESSLIST_ID<>CONNECTION_ID()) \
         UNION ALL SELECT TABLE_SCHEMA FROM information_schema.VIEWS WHERE DEFINER IN ({definers}) AND TABLE_SCHEMA NOT IN ({names}) \
         UNION ALL SELECT ROUTINE_SCHEMA FROM information_schema.ROUTINES WHERE DEFINER IN ({definers}) AND ROUTINE_SCHEMA NOT IN ({names}) \
         UNION ALL SELECT TRIGGER_SCHEMA FROM information_schema.TRIGGERS WHERE DEFINER IN ({definers}) AND TRIGGER_SCHEMA NOT IN ({names}) \
         UNION ALL SELECT EVENT_SCHEMA FROM information_schema.EVENTS WHERE DEFINER IN ({definers}) AND EVENT_SCHEMA NOT IN ({names}) \
         UNION ALL SELECT TABLE_SCHEMA FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA IN ({names}) AND TABLE_SCHEMA<>REFERENCED_TABLE_SCHEMA"
    );
    let mut drop = format!(
        "SELECT 'database.in_use' FROM DUAL WHERE EXISTS ({blockers});\n\
         SET @orbit_guard = IF(EXISTS ({blockers}), 'SELECT 1 FROM orbit_in_use.refused', 'DO 0');\n\
         PREPARE orbit_guard FROM @orbit_guard;\nEXECUTE orbit_guard;\nDEALLOCATE PREPARE orbit_guard;\n"
    );
    for name in databases {
        let _ = writeln!(drop, "DROP DATABASE IF EXISTS `{name}`;");
    }
    for name in users {
        let _ = writeln!(drop, "DROP USER IF EXISTS '{name}'@'%';");
    }
    Statements {
        drop,
        gone: format!(
            "SET @orbit_left = IF(EXISTS (SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME IN ({names}) UNION ALL SELECT User FROM mysql.user WHERE User IN ({roles}) AND Host='%'), 'SELECT 1 FROM orbit_destroy_incomplete.refused', 'DO 0');\n\
             PREPARE orbit_left FROM @orbit_left;\nEXECUTE orbit_left;\nDEALLOCATE PREPARE orbit_left;\n"
        ),
        ..Statements::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn keeps_the_stock_database_removal_guards_and_statement_order() {
        let databases = ["sample", "sample_test"].map(str::to_owned);
        let users = ["reader", "writer"].map(str::to_owned);
        // Generated with PHP DatabaseStatements::destroy for these identifiers.
        for (driver, expected) in [
            (
                "pgsql",
                "c39bacda96f36bc7f13ddd14da33d2d48d729423f98c21c28f41a42c49965b9f",
            ),
            (
                "mysql",
                "841e6b789f777a2615521a938edbe0a4654a6e692b5ba5b28a9254372b31e4a2",
            ),
            (
                "redis",
                "7f4eb8365f34c0e9caf75abf57dd8f8765c3a0b08895a2f591c82c562919082b",
            ),
        ] {
            let plan = render(driver, &databases, &users).unwrap();
            let sql = [plan.fence, plan.drop, plan.gone, plan.restore].concat();
            assert_eq!(hex::encode(Sha256::digest(sql)), expected, "{driver}");
        }
    }

    #[test]
    fn refuses_identifiers_that_would_change_the_plan() {
        assert!(render("pgsql", &["bad\"name".into()], &[]).is_none());
        assert!(render("mysql", &[], &["some'user".into()]).is_none());
        assert!(render("redis", &[], &["another\ncommand".into()]).is_none());
    }
}
