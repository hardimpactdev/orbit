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
        owner: "shop",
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
    Found {
        roles: roles.iter().map(|(n, r)| ((*n).to_owned(), *r)).collect(),
        database,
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
fn the_drop_closes_the_database_and_counts_blockers_before_anything_goes() {
    let sql = drop_sql(Some(("shop", held(10))), &[("reader", 11), ("shop", 10)]);
    let at = |needle: &str| {
        sql.find(needle)
            .unwrap_or_else(|| panic!("{needle} in {sql}"))
    };
    assert!(!sql.contains("DROP OWNED"));
    assert!(at("oid = 500 AND datname = 'shop' AND datdba = 10") < at("ALLOW_CONNECTIONS false"));
    assert!(at("ALLOW_CONNECTIONS false") < at("RAISE EXCEPTION 'database.in_use'"));
    assert!(at("RAISE EXCEPTION 'database.in_use'") < at("DROP DATABASE \"shop\""));
    assert!(at("DROP DATABASE \"shop\"") < at("DROP ROLE IF EXISTS \"reader\""));
    assert!(sql.ends_with("DROP ROLE IF EXISTS \"shop\";\n"));
    assert!(sql.contains("pg_subscription WHERE subdbid = 500"));
    assert!(sql.contains("rolname = 'reader' AND oid <> 11"));
    assert_eq!(
        drop_sql(None, &[]),
        "",
        "a removal that owns nothing touches nothing"
    );
}

#[test]
fn blockers_cover_sessions_replication_subscriptions_and_outside_dependencies() {
    let sql = blockers_sql(Some(("shop", 500)), &[("shop", 10)]);
    for part in [
        "pg_stat_activity WHERE datid = 500",
        "pg_replication_slots WHERE datoid = 500",
        "pg_prepared_xacts WHERE database = 'shop'",
        "pg_subscription WHERE subdbid = 500",
        "refobjid = ANY (ARRAY[10]::oid[]) AND dep.dbid <> 500",
    ] {
        assert!(sql.contains(part), "{part} in {sql}");
    }
    let roles_only = blockers_sql(None, &[("shop", 10)]);
    assert!(!roles_only.contains("dbid <>"), "{roles_only}");
    assert_eq!(blockers_sql(None, &[]), "SELECT 0");
}

#[test]
fn the_plan_is_checked() {
    let ok = json!({"database": "shop", "owner": "shop", "users": [{"name": "reader", "replication": false}],
        "attempt": ATTEMPT, "strict": true});
    let p = Plan::from_params(&ok).unwrap();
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
        assert_eq!(Plan::from_params(&params).unwrap_err(), err, "{key}");
    }
}

#[test]
fn the_read_parses_roles_and_the_database() {
    let f = parse_found(
        "role|shop|16384|f|f|t\nrole|reader|16385|t|f|f\ndatabase|shop|16386|16384|t\n",
    )
    .unwrap();
    assert_eq!(f.roles["shop"], role(16384, true));
    assert!(f.roles["reader"].elevated);
    assert_eq!(
        f.database,
        Some(Held {
            oid: 16386,
            owner: 16384,
            allow_connections: true
        })
    );
    assert!(parse_found("role|shop|x|f|f|t\n").is_err());
    let sql = read_sql(&plan(true));
    assert!(sql.contains("rolname IN ('shop','reader')"));
    assert!(sql.contains(&format!(
        "coalesce(shobj_description(oid, 'pg_authid') = '{ATTEMPT}', false)"
    )));
}

/// Against a real PostgreSQL 18 container named `<ORBIT_TEST_PG_PREFIX>-postgres` (`postgres` superuser on its socket,
/// password logins over TCP). Run with `cargo test -p orbit-agent -- --ignored database::destroy::tests::pg`.
mod pg {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::super::super::{as_login, create};
    use super::*;
    use crate::executor::roles::database::container;

    fn ctx() -> Context {
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.prefix = std::env::var("ORBIT_TEST_PG_PREFIX")
            .expect("ORBIT_TEST_PG_PREFIX names the throwaway PostgreSQL container's prefix");
        ctx
    }

    fn sql(ctx: &Context, statements: &str) -> String {
        admin(ctx, statements).unwrap_or_else(|e| panic!("{statements}: {e}"))
    }

    fn sql_in(ctx: &Context, database: &str, statements: &str) -> String {
        sql(ctx, &format!("\\connect {database}\n{statements}"))
    }

    fn one(ctx: &Context, query: &str) -> String {
        sql(ctx, query).trim().to_owned()
    }

    fn attempt() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Clears what a test leaves, whoever made it.
    fn clean(ctx: &Context, database: &str, roles: &[&str]) {
        let mut s = format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE);\n");
        for r in roles {
            s.push_str(&format!("DROP ROLE IF EXISTS \"{r}\";\n"));
        }
        sql(ctx, &s);
    }

    fn create_params(name: &str, attempt: &str) -> Value {
        json!({"database": name, "username": name, "password": format!("pw-{name}"), "attempt": attempt})
    }

    fn destroy_params(name: &str, attempt: &str, strict: bool) -> Value {
        json!({"database": name, "owner": name, "users": [], "attempt": attempt, "strict": strict})
    }

    fn rows(ctx: &Context, database: &str) -> String {
        sql_in(ctx, database, "SELECT count(*) FROM orders;\n")
            .trim()
            .to_owned()
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_foreign_database_survives_a_failed_create_and_its_destroy() {
        let ctx = ctx();
        let name = "dbfix_foreign_db";
        clean(&ctx, name, &[name]);
        sql(&ctx, &format!("CREATE DATABASE \"{name}\";\n"));
        sql_in(
            &ctx,
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1), (2);\n",
        );
        let attempt = attempt();

        let err = create(&ctx, &create_params(name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        assert_eq!(
            one(
                &ctx,
                &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}';\n")
            ),
            "0",
            "the refused create made no login"
        );
        // The created connection's removal refuses; the failed one's goes and keeps the server's database.
        let err = destroy(&ctx, &destroy_params(name, &attempt, true)).unwrap_err();
        assert!(err.starts_with("database.ownership_unproven"), "{err}");
        let out = destroy(&ctx, &destroy_params(name, &attempt, false)).unwrap();
        assert_eq!(out["dropped"], false);
        assert_eq!(out["kept"], json!([name]));
        assert_eq!(rows(&ctx, name), "2");
        clean(&ctx, name, &[name]);
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_login_the_server_held_keeps_its_password_and_refuses_the_create() {
        let ctx = ctx();
        let name = "dbfix_foreign_role";
        clean(&ctx, name, &[name]);
        sql(
            &ctx,
            &format!(
                "CREATE ROLE \"{name}\" LOGIN BYPASSRLS PASSWORD 'old-password';\nCREATE ROLE dbfix_group;\nGRANT dbfix_group TO \"{name}\";\n"
            ),
        );
        let attempt = attempt();
        let err = create(&ctx, &create_params(name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        // Plain logins too: the guard is the tag, not the attributes.
        sql(&ctx, &format!("ALTER ROLE \"{name}\" NOBYPASSRLS;\n"));
        let err = create(&ctx, &create_params(name, &attempt)).unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");

        assert_eq!(
            as_login(
                &ctx,
                name,
                "old-password",
                "postgres",
                "SELECT current_user;\n"
            )
            .unwrap()
            .trim(),
            name
        );
        assert!(as_login(&ctx, name, &format!("pw-{name}"), "postgres", "SELECT 1;\n").is_err());
        assert_eq!(
            one(
                &ctx,
                &format!("SELECT count(*) FROM pg_database WHERE datname = '{name}';\n")
            ),
            "0"
        );
        let out = destroy(&ctx, &destroy_params(name, &attempt, false)).unwrap();
        assert_eq!(out["users"], json!([]));
        assert_eq!(out["kept"], json!([name]));
        assert_eq!(
            one(
                &ctx,
                &format!(
                    "SELECT count(*) FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.member WHERE r.rolname = '{name}';\n"
                )
            ),
            "1"
        );
        clean(&ctx, name, &[name, "dbfix_group"]);
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_created_database_runs_again_and_is_destroyed_whole() {
        let ctx = ctx();
        let name = "dbfix_owned";
        clean(&ctx, name, &[name]);
        let attempt = attempt();
        create(&ctx, &create_params(name, &attempt)).unwrap();
        // A create that runs again after a Gateway restart finds its own tagged owner and database.
        create(&ctx, &create_params(name, &attempt)).unwrap();
        // Another attempt does not take them over.
        let err = create(
            &ctx,
            &create_params(name, &uuid::Uuid::new_v4().simple().to_string()),
        )
        .unwrap_err();
        assert!(err.starts_with("database.name_conflict"), "{err}");
        as_login(
            &ctx,
            name,
            &format!("pw-{name}"),
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1);\n",
        )
        .unwrap();
        let out = destroy(&ctx, &destroy_params(name, &attempt, true)).unwrap();
        assert_eq!(out["dropped"], true);
        assert_eq!(out["users"], json!([name]));
        assert_eq!(
            one(
                &ctx,
                &format!(
                    "SELECT (SELECT count(*) FROM pg_database WHERE datname = '{name}') + (SELECT count(*) FROM pg_roles WHERE rolname = '{name}');\n"
                )
            ),
            "0"
        );
    }

    fn created_with_orders(ctx: &Context, name: &str, attempt: &str) {
        clean(ctx, name, &[name]);
        create(ctx, &create_params(name, attempt)).unwrap();
        as_login(
            ctx,
            name,
            &format!("pw-{name}"),
            name,
            "CREATE TABLE orders (id int);\nINSERT INTO orders VALUES (1), (2), (3);\n",
        )
        .unwrap();
    }

    fn allows_connections(ctx: &Context, name: &str) -> String {
        one(
            ctx,
            &format!("SELECT datallowconn FROM pg_database WHERE datname = '{name}';\n"),
        )
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_subscription_refuses_the_destroy_before_anything_is_dropped() {
        let ctx = ctx();
        let name = "dbfix_subscribed";
        let attempt = attempt();
        created_with_orders(&ctx, name, &attempt);
        sql_in(
            &ctx,
            name,
            "CREATE SUBSCRIPTION dbfix_sub CONNECTION 'dbname=nowhere' PUBLICATION p WITH (connect = false);\n",
        );
        let err = destroy(&ctx, &destroy_params(name, &attempt, true)).unwrap_err();
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&ctx, name), "3", "every row is still there");
        assert_eq!(allows_connections(&ctx, name), "t");
        sql_in(
            &ctx,
            name,
            "ALTER SUBSCRIPTION dbfix_sub SET (slot_name = NONE);\nDROP SUBSCRIPTION dbfix_sub;\n",
        );
        destroy(&ctx, &destroy_params(name, &attempt, true)).unwrap();
    }

    /// A client that holds a session in `database` until killed.
    fn session(ctx: &Context, database: &str) -> Child {
        let child = Command::new("docker")
            .args([
                "exec",
                "-u",
                "postgres",
                &container(&ctx.roles),
                "psql",
                "-d",
                database,
                "-c",
                "SELECT pg_sleep(60)",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while one(
            ctx,
            &format!("SELECT count(*) FROM pg_stat_activity WHERE datname = '{database}';\n"),
        ) == "0"
        {
            assert!(Instant::now() < until, "the session never started");
            std::thread::sleep(Duration::from_millis(100));
        }
        child
    }

    /// Ends the held session: its backend inside the container, then the client.
    fn end(ctx: &Context, database: &str, mut client: Child) {
        sql(
            ctx,
            &format!(
                "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = '{database}';\n"
            ),
        );
        let _ = client.kill();
        let _ = client.wait();
    }

    #[test]
    #[ignore = "needs a throwaway PostgreSQL 18 container"]
    fn a_client_that_connects_after_the_check_leaves_every_table() {
        let ctx = ctx();
        let name = "dbfix_reconnect";
        let attempt = attempt();
        created_with_orders(&ctx, name, &attempt);
        let params = destroy_params(name, &attempt, true);
        let plan = Plan::from_params(&params).unwrap();
        let removal = prepare(&ctx, &plan).unwrap();
        removal.check(&ctx).unwrap();
        // A pooled client reconnects between the check and the drop.
        let client = session(&ctx, name);
        let err = removal.run(&ctx).unwrap_err();
        end(&ctx, name, client);
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&ctx, name), "3", "every row is still there");
        assert_eq!(allows_connections(&ctx, name), "t");
        assert_eq!(
            one(
                &ctx,
                &format!("SELECT count(*) FROM pg_roles WHERE rolname = '{name}';\n")
            ),
            "1"
        );
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            match destroy(&ctx, &params) {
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
        let ctx = ctx();
        let name = "dbfix_fenced";
        let attempt = attempt();
        created_with_orders(&ctx, name, &attempt);
        let client = session(&ctx, name);
        let err = destroy(&ctx, &destroy_params(name, &attempt, true)).unwrap_err();
        end(&ctx, name, client);
        assert!(err.starts_with("database.in_use"), "{err}");
        assert_eq!(rows(&ctx, name), "3");
        assert_eq!(allows_connections(&ctx, name), "t");
        clean(&ctx, name, &[name]);
    }
}
