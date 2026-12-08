use super::*;

const ATTEMPT: &str = "0123456789abcdef0123456789abcdef";

fn role(oid: i64, tagged: bool) -> Role {
    Role {
        oid,
        elevated: false,
        replication: false,
        tagged,
    }
}

fn plan(strict: bool) -> Plan<'static> {
    Plan {
        database: "shop",
        databases: vec!["shop"],
        owner: "shop",
        drop_owner: true,
        adopt_owner: false,
        test_prefix: None,
        users: vec![("reader", false)],
        attempt: Some(ATTEMPT),
        strict,
    }
}

fn held(owner: i64) -> Held {
    Held {
        oid: 500,
        owner,
        allow_connections: true,
    }
}

fn found(roles: &[(&str, Role)], database: Option<Held>) -> Found {
    let mut databases = HashMap::new();
    if let Some(h) = database {
        databases.insert("shop".to_owned(), h);
    }
    Found {
        roles: roles.iter().map(|(n, r)| ((*n).to_owned(), *r)).collect(),
        databases,
    }
}

#[test]
fn the_tagged_owner_and_the_database_it_holds_are_orbits() {
    let f = found(
        &[("shop", role(10, true)), ("reader", role(11, false))],
        Some(held(10)),
    );
    let c = classify(&plan(true), &f);
    assert!(c.foreign(&plan(true)).is_empty());
    assert_eq!(c.own_database(), Some(held(10)));
    assert_eq!(c.own_roles(&plan(true)), [("reader", 11), ("shop", 10)]);
}

#[test]
fn a_database_the_server_held_before_is_never_orbits() {
    // A failed create of `shop` against the server's own database: no owner was made.
    let f = found(&[], Some(held(1)));
    let c = classify(&plan(false), &f);
    assert_eq!(c.foreign(&plan(false)), ["shop"]);
    assert_eq!(c.own_database(), None);
    assert!(c.own_roles(&plan(false)).is_empty());
}

#[test]
fn an_untagged_or_elevated_owner_is_foreign_and_so_is_its_database() {
    for owner in [
        role(10, false),
        Role {
            elevated: true,
            ..role(10, true)
        },
        Role {
            replication: true,
            ..role(10, true)
        },
    ] {
        let c = classify(&plan(true), &found(&[("shop", owner)], Some(held(10))));
        assert_eq!(c.foreign(&plan(true)), ["shop", "shop"], "{owner:?}");
        assert_eq!(c.own_database(), None);
        assert!(c.own_roles(&plan(true)).is_empty());
    }
    // A connection recorded without a create attempt proves no owner.
    let untagged = Plan {
        attempt: None,
        ..plan(true)
    };
    let c = classify(&untagged, &found(&[("shop", role(10, false))], None));
    assert_eq!(c.foreign(&untagged), ["shop"]);
}

#[test]
fn an_extra_login_with_unrecorded_replication_is_foreign() {
    let replicating = Role {
        replication: true,
        ..role(11, false)
    };
    let f = found(&[("reader", replicating)], None);
    assert_eq!(classify(&plan(true), &f).foreign(&plan(true)), ["reader"]);
    let recorded = Plan {
        users: vec![("reader", true)],
        ..plan(true)
    };
    assert!(classify(&recorded, &f).foreign(&recorded).is_empty());
}

#[test]
fn pool_databases_and_shared_owner_follow_drop_owner_and_adopt_rules() {
    let params = json!({
        "database": "app",
        "databases": ["app", "app_test", "app_test_test_1", "app_test_test_2"],
        "owner": "proj_default",
        "drop_owner": false,
        "adopt_owner": true,
        "users": [],
        "attempt": ATTEMPT,
        "strict": true,
    });
    let p = Plan::from_params(Driver::Pgsql, &params).unwrap();
    assert_eq!(
        p.databases,
        ["app", "app_test", "app_test_test_1", "app_test_test_2"]
    );
    assert!(!p.drop_owner);
    assert!(p.adopt_owner);

    let mut dbs = HashMap::new();
    for (idx, name) in p.databases.iter().enumerate() {
        dbs.insert(
            (*name).to_owned(),
            Held {
                oid: 500 + idx as i64,
                owner: 10,
                allow_connections: true,
            },
        );
    }
    // Adopted plain owner (tagged=false because another DB in the same Instance created it) is accepted.
    let f = Found {
        roles: HashMap::from([("proj_default".to_owned(), role(10, false))]),
        databases: dbs,
    };
    let c = classify(&p, &f);
    assert!(c.foreign(&p).is_empty());
    assert_eq!(c.own_databases().len(), 4);
    // Shared owner stays because drop_owner is false.
    assert!(c.own_roles(&p).is_empty());

    // When drop_owner is true (last DB for that Instance), the owner IS included for drop.
    let mut last_params = params.clone();
    last_params["drop_owner"] = json!(true);
    let last_p = Plan::from_params(Driver::Pgsql, &last_params).unwrap();
    let last_c = classify(&last_p, &f);
    assert_eq!(last_c.own_roles(&last_p), [("proj_default", 10)]);
}

#[test]
fn the_drop_closes_the_database_and_counts_blockers_before_anything_goes() {
    assert_eq!(
        fence_database_sql("shop"),
        "ALTER DATABASE \"shop\" ALLOW_CONNECTIONS false"
    );
    assert_eq!(
        restore_database_sql("shop", true),
        "ALTER DATABASE \"shop\" ALLOW_CONNECTIONS true"
    );
    assert_eq!(
        restore_database_sql("shop", false),
        "ALTER DATABASE \"shop\" ALLOW_CONNECTIONS false"
    );
    assert_eq!(drop_database_sql("shop"), "DROP DATABASE \"shop\"");
    assert_eq!(drop_role_sql("reader"), "DROP ROLE IF EXISTS \"reader\"");
    assert_eq!(drop_role_sql("shop"), "DROP ROLE IF EXISTS \"shop\"");
    for sql in [
        fence_database_sql("shop"),
        drop_database_sql("shop"),
        drop_role_sql("shop"),
    ] {
        assert!(!sql.contains("DROP OWNED"), "{sql}");
    }
    assert!(
        VERIFY_DB_OID_SQL
            .contains("oid::bigint = $1 AND datname = $2::name AND datdba::bigint = $3")
    );
    assert!(VERIFY_ROLE_STALE_SQL.contains("rolname = $1::name AND oid::bigint <> $2"));
}

#[test]
fn blockers_cover_sessions_replication_subscriptions_and_outside_dependencies() {
    for part in [
        "pg_stat_activity WHERE datid::bigint = $1",
        "pg_replication_slots WHERE datoid::bigint = $1",
        "pg_prepared_xacts WHERE database = $2::name",
        "pg_subscription WHERE subdbid::bigint = $1",
    ] {
        assert!(
            DB_BLOCKERS_SQL.contains(part),
            "{part} in {DB_BLOCKERS_SQL}"
        );
    }
    assert!(
        ROLE_BLOCKERS_OUTSIDE_DB_SQL
            .contains("refobjid::bigint = ANY($1) AND NOT (dep.dbid::bigint = ANY($2))"),
        "{ROLE_BLOCKERS_OUTSIDE_DB_SQL}"
    );
    assert!(
        !ROLE_BLOCKERS_ALL_SQL.contains("dbid <>"),
        "{ROLE_BLOCKERS_ALL_SQL}"
    );
}

#[test]
fn the_plan_is_checked() {
    let ok = json!({"database": "shop", "owner": "shop", "users": [{"name": "reader", "replication": false}],
        "attempt": ATTEMPT, "strict": true});
    let p = Plan::from_params(Driver::Pgsql, &ok).unwrap();
    assert_eq!(p.users, [("reader", false)]);
    assert!(p.strict);
    for (key, bad, err) in [
        ("owner", json!("postgres"), "params.owner is a system role"),
        (
            "users",
            json!([{"name": "pg_monitor", "replication": false}]),
            "params.users holds an invalid name",
        ),
        (
            "users",
            json!([{"name": "shop", "replication": false}]),
            "params.users holds an invalid name",
        ),
        (
            "attempt",
            json!("x'; DROP DATABASE shop; --"),
            "params.attempt must be 32 lower-case hex digits",
        ),
        ("strict", json!(null), "params.strict must be a boolean"),
    ] {
        let mut params = ok.clone();
        params[key] = bad;
        assert_eq!(
            Plan::from_params(Driver::Pgsql, &params).unwrap_err(),
            err,
            "{key}"
        );
    }
}

/// A destroy takes every name the create and register take: one length rule per engine.
#[test]
fn the_plan_takes_the_engine_name_lengths() {
    let mysql_db = "d".repeat(64);
    let mysql_owner = "o".repeat(32);
    let params = json!({"database": mysql_db, "databases": [mysql_db], "test_prefix": mysql_db,
        "owner": mysql_owner, "users": [{"name": "r".repeat(32), "replication": false}],
        "attempt": ATTEMPT, "strict": true});
    let plan = Plan::from_params(Driver::Mysql, &params).unwrap();
    assert_eq!(plan.database, mysql_db);
    assert_eq!(plan.owner, mysql_owner);
    for (key, bad) in [
        ("database", json!("d".repeat(65))),
        ("owner", json!("o".repeat(33))),
        (
            "users",
            json!([{"name": "r".repeat(33), "replication": false}]),
        ),
    ] {
        let mut params = params.clone();
        params[key] = bad;
        assert!(Plan::from_params(Driver::Mysql, &params).is_err(), "{key}");
    }
    // PostgreSQL identifiers stay at 63 bytes.
    let pg = json!({"database": "d".repeat(64), "owner": "shop", "users": [],
        "attempt": ATTEMPT, "strict": true});
    assert!(Plan::from_params(Driver::Pgsql, &pg).is_err());
    let pg = json!({"database": "d".repeat(63), "owner": "o".repeat(63), "users": [],
        "attempt": ATTEMPT, "strict": true});
    assert!(Plan::from_params(Driver::Pgsql, &pg).is_ok());
}

#[test]
fn the_read_queries_roles_and_the_database_with_parameters() {
    assert!(ROLES_READ_SQL.contains("rolname::text = ANY($1)"));
    assert!(
        ROLES_READ_SQL
            .contains("coalesce(shobj_description(r.oid, 'pg_authid') = $2::text, false)")
    );
    assert!(DATABASE_READ_SQL.contains("datname::text = ANY($1)"));
    let f = found(
        &[
            ("shop", role(16384, true)),
            (
                "reader",
                Role {
                    elevated: true,
                    ..role(16385, false)
                },
            ),
        ],
        Some(Held {
            oid: 16386,
            owner: 16384,
            allow_connections: true,
        }),
    );
    assert_eq!(f.roles["shop"], role(16384, true));
    assert!(f.roles["reader"].elevated);
    assert_eq!(
        f.databases.get("shop").copied(),
        Some(Held {
            oid: 16386,
            owner: 16384,
            allow_connections: true
        })
    );
}

/// Against a real PostgreSQL 18 container named `<ORBIT_TEST_PG_PREFIX>-postgres` (reachable over its private IPv4
/// address through sqlx). Run with `ORBIT_TEST_PG_PREFIX=<prefix> cargo test -p orbit-agent -- --ignored database::destroy::tests::pg`.
mod pg {
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::super::super::{create, pg_test};
    use super::*;

    fn target() -> pg_test::Target {
        pg_test::Target::from_env()
    }

    fn attempt() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Clears what a test leaves, whoever made it.
    fn clean(t: &pg_test::Target, database: &str, roles: &[&str]) {
        t.admin_exec(
            "postgres",
            &format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)"),
        );
        for r in roles {
            t.admin_exec("postgres", &format!("DROP ROLE IF EXISTS \"{r}\""));
        }
    }

    fn create_params(t: &pg_test::Target, name: &str, attempt: &str) -> Value {
        json!({
            "address": t.address.to_string(),
            "root_password": t.root_password,
            "database": name,
            "username": name,
            "password": format!("pw-{name}"),
            "attempt": attempt,
        })
    }

    fn destroy_params(t: &pg_test::Target, name: &str, attempt: &str, strict: bool) -> Value {
        json!({
            "address": t.address.to_string(),
            "root_password": t.root_password,
            "database": name,
            "owner": name,
            "users": [],
            "attempt": attempt,
            "strict": strict,
        })
    }

    fn rows(t: &pg_test::Target, database: &str) -> String {
        t.admin_scalar_text(database, "SELECT count(*)::text FROM orders")
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_foreign_database_survives_a_failed_create_and_its_destroy() {
        let t = target();
        let name = "dbfix_foreign_db";
        clean(&t, name, &[name]);
        t.admin_exec("postgres", &format!("CREATE DATABASE \"{name}\";\n"));
        t.admin_exec(
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1), (2);\n",
        );
        let attempt = attempt();

        let err = create(&t.ctx, &create_params(&t, name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        assert_eq!(
            t.admin_scalar_text(
                "postgres",
                &format!("SELECT count(*)::text FROM pg_roles WHERE rolname = '{name}'")
            ),
            "0",
            "the refused create made no login"
        );
        // The created connection's removal refuses; the failed one's goes and keeps the server's database.
        let err = destroy(&t.ctx, &destroy_params(&t, name, &attempt, true)).unwrap_err();
        assert!(err.starts_with("database.ownership_unproven"), "{err}");
        let out = destroy(&t.ctx, &destroy_params(&t, name, &attempt, false)).unwrap();
        assert_eq!(out["dropped"], false);
        assert_eq!(out["kept"], json!([name]));
        assert_eq!(rows(&t, name), "2");
        clean(&t, name, &[name]);
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_login_the_server_held_keeps_its_password_and_refuses_the_create() {
        let t = target();
        let name = "dbfix_foreign_role";
        clean(&t, name, &[name, "dbfix_group"]);
        t.admin_exec(
            "postgres",
            &format!(
                "CREATE ROLE \"{name}\" LOGIN BYPASSRLS PASSWORD 'old-password';\nCREATE ROLE dbfix_group;\nGRANT dbfix_group TO \"{name}\";\n"
            ),
        );
        let attempt = attempt();
        let err = create(&t.ctx, &create_params(&t, name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        // Plain logins too: the guard is the tag, not the attributes.
        t.admin_exec("postgres", &format!("ALTER ROLE \"{name}\" NOBYPASSRLS;\n"));
        let err = create(&t.ctx, &create_params(&t, name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");

        assert_eq!(
            t.login_scalar_text(
                name,
                "old-password",
                "postgres",
                "SELECT current_user::text"
            )
            .unwrap(),
            name
        );
        assert!(
            t.login_exec(name, &format!("pw-{name}"), "postgres", "SELECT 1")
                .is_err()
        );
        assert_eq!(
            t.admin_scalar_text(
                "postgres",
                &format!("SELECT count(*)::text FROM pg_database WHERE datname = '{name}'")
            ),
            "0"
        );
        let out = destroy(&t.ctx, &destroy_params(&t, name, &attempt, false)).unwrap();
        assert_eq!(out["users"], json!([]));
        assert_eq!(out["kept"], json!([name]));
        assert_eq!(
            t.admin_scalar_text(
                "postgres",
                &format!(
                    "SELECT count(*)::text FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.member WHERE r.rolname = '{name}'"
                )
            ),
            "1"
        );
        clean(&t, name, &[name, "dbfix_group"]);
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_created_database_runs_again_and_is_destroyed_whole() {
        let t = target();
        let name = "dbfix_owned";
        clean(&t, name, &[name]);
        let attempt = attempt();
        create(&t.ctx, &create_params(&t, name, &attempt)).unwrap();
        // A create that runs again after a Gateway restart finds its own tagged owner and database.
        create(&t.ctx, &create_params(&t, name, &attempt)).unwrap();
        // Another attempt does not take them over.
        let err = create(
            &t.ctx,
            &create_params(&t, name, &uuid::Uuid::new_v4().simple().to_string()),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        t.login_exec(
            name,
            &format!("pw-{name}"),
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1);\n",
        )
        .unwrap();
        let out = destroy(&t.ctx, &destroy_params(&t, name, &attempt, true)).unwrap();
        assert_eq!(out["dropped"], true);
        assert_eq!(out["users"], json!([name]));
        assert_eq!(
            t.admin_scalar_text(
                "postgres",
                &format!(
                    "SELECT ((SELECT count(*) FROM pg_database WHERE datname = '{name}') + (SELECT count(*) FROM pg_roles WHERE rolname = '{name}'))::text"
                )
            ),
            "0"
        );
    }

    fn created_with_orders(t: &pg_test::Target, name: &str, attempt: &str) {
        clean(t, name, &[name]);
        create(&t.ctx, &create_params(t, name, attempt)).unwrap();
        t.login_exec(
            name,
            &format!("pw-{name}"),
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1), (2), (3);\n",
        )
        .unwrap();
    }

    fn allows_connections(t: &pg_test::Target, name: &str) -> String {
        t.admin_scalar_text(
            "postgres",
            &format!("SELECT datallowconn::text FROM pg_database WHERE datname = '{name}'"),
        )
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_subscription_refuses_the_destroy_before_anything_is_dropped() {
        let t = target();
        let name = "dbfix_subscribed";
        let attempt = attempt();
        created_with_orders(&t, name, &attempt);
        t.admin_exec(
            name,
            "CREATE SUBSCRIPTION dbfix_sub CONNECTION 'dbname=nowhere' PUBLICATION p WITH (connect = false);\n",
        );
        let err = destroy(&t.ctx, &destroy_params(&t, name, &attempt, true)).unwrap_err();
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&t, name), "3", "every row is still there");
        assert_eq!(allows_connections(&t, name), "true");
        t.admin_exec(name, "ALTER SUBSCRIPTION dbfix_sub SET (slot_name = NONE)");
        t.admin_exec(name, "DROP SUBSCRIPTION dbfix_sub");
        destroy(&t.ctx, &destroy_params(&t, name, &attempt, true)).unwrap();
    }

    /// A sqlx client holding an open session in `database` until terminated.
    fn hold_session(t: &pg_test::Target, database: &str) -> JoinHandle<()> {
        let options = t.admin().pg_options(database, None);
        let handle = std::thread::spawn(move || {
            let _ = session::block_on(async {
                if let Ok(mut conn) = sqlx::ConnectOptions::connect(&options).await {
                    let _ = sqlx::raw_sql("SELECT pg_sleep(60)")
                        .execute(&mut conn)
                        .await;
                    let _ = conn.close().await;
                }
            });
        });
        let until = Instant::now() + Duration::from_secs(20);
        while t.admin_scalar_text(
            "postgres",
            &format!("SELECT count(*)::text FROM pg_stat_activity WHERE datname = '{database}'"),
        ) == "0"
        {
            assert!(Instant::now() < until, "the session never started");
            std::thread::sleep(Duration::from_millis(100));
        }
        handle
    }

    /// Ends the held session: its backend on the server, then the client thread.
    fn end(t: &pg_test::Target, database: &str, client: JoinHandle<()>) {
        t.admin_exec(
            "postgres",
            &format!(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = '{database}';\n"
            ),
        );
        let _ = client.join();
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_client_that_connects_after_the_check_leaves_every_table() {
        let t = target();
        let name = "dbfix_reconnect";
        let attempt = attempt();
        created_with_orders(&t, name, &attempt);
        let params = destroy_params(&t, name, &attempt, true);
        let plan = Plan::from_params(Driver::Pgsql, &params).unwrap();
        let admin = t.admin();
        let removal = prepare(&t.ctx, &admin, &plan).unwrap();
        removal.check(&t.ctx, &admin).unwrap();
        // A pooled client reconnects between the check and the drop.
        let client = hold_session(&t, name);
        let err = removal.run(&t.ctx, &admin).unwrap_err();
        end(&t, name, client);
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&t, name), "3", "every row is still there");
        assert_eq!(allows_connections(&t, name), "true");
        assert_eq!(
            t.admin_scalar_text(
                "postgres",
                &format!("SELECT count(*)::text FROM pg_roles WHERE rolname = '{name}'")
            ),
            "1"
        );
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            match destroy(&t.ctx, &params) {
                Ok(_) => break,
                Err(e) if e.starts_with("database.in_use") && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_held_session_refuses_the_destroy_and_reopens_the_database() {
        let t = target();
        let name = "dbfix_fenced";
        let attempt = attempt();
        created_with_orders(&t, name, &attempt);
        let client = hold_session(&t, name);
        let err = destroy(&t.ctx, &destroy_params(&t, name, &attempt, true)).unwrap_err();
        end(&t, name, client);
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&t, name), "3");
        assert_eq!(allows_connections(&t, name), "true");
        clean(&t, name, &[name]);
    }

    #[test]
    fn mysql_blockers_sql_includes_metadata_locks_and_cross_schema_definers() {
        assert_eq!(mysql_blockers_sql(&[], &[]), "");

        let both = mysql_blockers_sql(&["shop", "shop_test"], &["shop_owner", "reader"]);
        assert!(both.contains("performance_schema.metadata_locks"));
        assert!(both.contains("locks.OBJECT_SCHEMA IN ('shop','shop_test')"));
        assert!(both.contains(
            "threads.PROCESSLIST_ID IS NULL OR threads.PROCESSLIST_ID <> CONNECTION_ID()"
        ));
        assert!(both.contains("information_schema.PROCESSLIST WHERE DB IN ('shop','shop_test')"));
        assert!(
            both.contains("information_schema.PROCESSLIST WHERE USER IN ('shop_owner','reader')")
        );
        assert!(both.contains("information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA IN ('shop','shop_test') AND TABLE_SCHEMA NOT IN ('shop','shop_test')"));
        for (table, col) in [
            ("VIEWS", "TABLE_SCHEMA"),
            ("ROUTINES", "ROUTINE_SCHEMA"),
            ("TRIGGERS", "TRIGGER_SCHEMA"),
            ("EVENTS", "EVENT_SCHEMA"),
        ] {
            let expected = format!(
                "SELECT 1 FROM information_schema.{table} WHERE DEFINER IN ('shop_owner@%','reader@%') AND {col} NOT IN ('shop','shop_test')"
            );
            assert!(both.contains(&expected), "missing {expected} in {both}");
        }

        // Users-only check (after schemas dropped) has no NOT IN filter.
        let users_only = mysql_blockers_sql(&[], &["reader"]);
        assert!(!users_only.contains("metadata_locks"));
        assert!(!users_only.contains("NOT IN"));
        assert!(users_only.contains("information_schema.VIEWS WHERE DEFINER IN ('reader@%')"));
        assert!(users_only.contains("information_schema.ROUTINES WHERE DEFINER IN ('reader@%')"));
        assert!(users_only.contains("information_schema.TRIGGERS WHERE DEFINER IN ('reader@%')"));
        assert!(users_only.contains("information_schema.EVENTS WHERE DEFINER IN ('reader@%')"));
    }
}
