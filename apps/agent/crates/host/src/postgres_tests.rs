//! `PostgreSQL` ensure actions against the fake `psql` from the `MySQL` tests.

use serde_json::{json, Value};

use std::fs;

use crate::mysql_tests::{
    assert_row_text_stays_out, password, put_state, system, world, Call, World,
};
use crate::postgres::{
    postgres_database_ensure, postgres_dump, postgres_grant_ensure, postgres_restore,
    postgres_role_ensure,
};

fn order(world: &crate::mysql_tests::World, database: &str, state: &str) -> Value {
    json!({
        "host": "127.0.0.1",
        "port": 5432,
        "user": "postgres",
        "password_file": password(world),
        "catalog": "postgres",
        "database": database,
        "state": state
    })
}

fn assert_psql(call: &Call) {
    assert_eq!(call.program, "psql");
    assert!(call.password_matches, "the password file reached psql");
    assert!(!call.password_in_argv, "the password reached argv");
    assert!(call.argv.iter().all(|arg| !arg.contains("s3cret-value")));
    assert_eq!(
        call.argv,
        vec![
            "--no-psqlrc",
            "--host",
            "127.0.0.1",
            "--port",
            "5432",
            "--username",
            "postgres",
            "--dbname",
            "postgres",
            "--no-align",
            "--tuples-only",
            "--quiet",
            "--set=ON_ERROR_STOP=1",
        ]
    );
}

fn neighbor(state: &Value) {
    assert_eq!(state["pg_databases"]["other"], "other");
    assert_eq!(state["pg_roles"]["other"], "t|f|f|f|f");
    assert_eq!(state["pg_grants"]["other|otherdb"][0], "CONNECT");
}

#[test]
fn postgres_creates_a_database_and_a_grant_and_a_repeat_changes_nothing() {
    let world = world(
        &json!({"pg_databases": {"other": "other"}, "pg_roles": {"owner": "t|f|f|f|f", "app": "t|f|f|f|f", "other": "t|f|f|f|f"}, "pg_grants": {"other|otherdb": ["CONNECT"]}}),
    );
    let system = system();
    let mut database = order(&world, "app", "present");
    database["owner"] = json!("owner");
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("create"),
        1
    );
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("replay"),
        0
    );
    let mut grant = order(&world, "app", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["TEMPORARY", "CONNECT"]);
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("grant"), 1);
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls
        .iter()
        .all(|call| !call.stdin.contains("otherdb") && !call.stdin.contains("\"other\"")));
    assert_psql(&calls[0]);
    let state = world.state();
    assert_eq!(state["pg_databases"]["app"], "owner");
    assert_eq!(
        state["pg_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it")
            .iter()
            .map(|item| item.as_str().expect("the fake recorded it"))
            .collect::<Vec<_>>(),
        vec!["CONNECT", "TEMPORARY"]
    );
    neighbor(&state);
}

#[test]
fn postgres_corrects_an_owner_a_superuser_and_a_wider_grant() {
    let world = world(&json!({
        "pg_databases": {"app": "old", "other": "other"},
        "pg_roles": {"app": "t|t|f|f|f", "owner": "t|f|f|f|f", "other": "t|f|f|f|f"},
        "pg_grants": {"app|app": ["CONNECT", "CREATE", "TEMPORARY"], "other|otherdb": ["CONNECT"]}
    }));
    let system = system();
    let mut database = order(&world, "app", "present");
    database["owner"] = json!("owner");
    database["expected_owner"] = json!("old");
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("owner"),
        1
    );
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("replay"),
        0
    );
    let role = json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(&world),
        "catalog": "postgres", "role": "app", "state": "present", "expected_role": "t|t|f|f|f"
    });
    assert_eq!(postgres_role_ensure(&system, &role).expect("role"), 1);
    assert_eq!(postgres_role_ensure(&system, &role).expect("replay"), 0);
    let mut grant = order(&world, "app", "present");
    grant["role"] = json!("app");
    grant["privileges"] = json!(["CONNECT"]);
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("narrow"), 1);
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == "ALTER DATABASE \"app\" OWNER TO \"owner\""));
    assert!(calls
        .iter()
        .any(|call| call.stdin.starts_with("ALTER ROLE \"app\"")));
    assert!(calls
        .iter()
        .any(|call| call.stdin == "REVOKE CREATE, TEMPORARY ON DATABASE \"app\" FROM \"app\""));
    assert!(calls.iter().all(|call| !call.stdin.contains("otherdb")));
    let state = world.state();
    assert_eq!(state["pg_databases"]["app"], "owner");
    assert_eq!(state["pg_roles"]["app"], "t|f|f|f|f");
    assert_eq!(
        state["pg_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it"),
        &vec![json!("CONNECT")]
    );
    neighbor(&state);
}

#[test]
fn postgres_drops_and_revokes_only_the_named_object() {
    let world = world(&json!({
        "pg_databases": {"app": "owner", "other": "other"},
        "pg_roles": {"app": "t|f|f|f|f", "owner": "t|f|f|f|f", "other": "t|f|f|f|f"},
        "pg_grants": {"app|app": ["CONNECT"], "other|otherdb": ["CONNECT"]}
    }));
    let system = system();
    let mut grant = order(&world, "app", "absent");
    grant["role"] = json!("app");
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("revoke"), 1);
    assert_eq!(postgres_grant_ensure(&system, &grant).expect("replay"), 0);
    assert_eq!(
        postgres_database_ensure(&system, &order(&world, "app", "absent")).expect("drop database"),
        1
    );
    let role = json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(&world),
        "catalog": "postgres", "role": "app", "state": "absent"
    });
    assert_eq!(postgres_role_ensure(&system, &role).expect("drop role"), 1);
    assert_eq!(postgres_role_ensure(&system, &role).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls
        .iter()
        .any(|call| call.stdin == "REVOKE CONNECT ON DATABASE \"app\" FROM \"app\""));
    assert!(calls
        .iter()
        .any(|call| call.stdin == "DROP DATABASE \"app\""));
    assert!(calls.iter().any(|call| call.stdin == "DROP ROLE \"app\""));
    assert!(calls
        .iter()
        .all(|call| !call.stdin.contains("otherdb") && !call.stdin.contains("\"other\"")));
    let state = world.state();
    assert!(state["pg_databases"].get("app").is_none());
    assert!(state["pg_roles"].get("app").is_none());
    assert_eq!(
        state["pg_grants"]["app|app"]
            .as_array()
            .expect("the fake recorded it")
            .len(),
        0
    );
    neighbor(&state);
}

#[test]
fn postgres_refuses_a_name_that_is_not_one_identifier_and_runs_nothing() {
    let world = world(&json!({}));
    let system = system();
    for database in ["app-db", "app.db", "\"app\"", "1app", ""] {
        let mut order = order(&world, database, "present");
        order["owner"] = json!("owner");
        let error = postgres_database_ensure(&system, &order).expect_err("refused");
        assert_eq!(error.code, "host.input_invalid");
    }
    let mut missing = order(&world, "app", "present");
    let error = postgres_database_ensure(&system, &missing).expect_err("owner");
    assert_eq!(error.code, "host.input_invalid");
    missing["state"] = json!("absent");
    missing["owner"] = json!("owner");
    let error = postgres_database_ensure(&system, &missing).expect_err("absent owner");
    assert_eq!(error.code, "host.input_invalid");
    assert!(world.calls().is_empty());
}

#[test]
fn postgres_creates_a_role_without_a_password_clause() {
    let world = world(&json!({"pg_roles": {"other": "t|f|f|f|f"}}));
    let system = system();
    let role = json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(&world),
        "catalog": "postgres", "role": "app", "state": "present"
    });
    assert_eq!(postgres_role_ensure(&system, &role).expect("create"), 1);
    assert_eq!(postgres_role_ensure(&system, &role).expect("replay"), 0);
    let calls = world.calls();
    assert!(calls.iter().any(|call| call.stdin
        == "CREATE ROLE \"app\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION"));
    assert!(calls
        .iter()
        .all(|call| !call.stdin.contains("PASSWORD") && !call.stdin.contains("other")));
    assert_eq!(world.state()["pg_roles"]["app"], "t|f|f|f|f");
    assert_eq!(world.state()["pg_roles"]["other"], "t|f|f|f|f");
}

#[test]
fn postgres_refuses_another_owner_and_a_privileged_role_until_the_order_names_them() {
    let world = world(&json!({
        "pg_databases": {"app": "old", "other": "other"},
        "pg_roles": {"app": "t|t|f|f|f", "other": "t|f|f|f|f"}
    }));
    let system = system();
    let mut database = order(&world, "app", "present");
    database["owner"] = json!("owner");
    let error = postgres_database_ensure(&system, &database).expect_err("unowned");
    assert_eq!(error.code, "postgres.name_conflict");
    database["expected_owner"] = json!("owner");
    let error = postgres_database_ensure(&system, &database).expect_err("wrong owner");
    assert_eq!(error.code, "postgres.name_conflict");
    let mut role = json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(&world),
        "catalog": "postgres", "role": "app", "state": "present"
    });
    let error = postgres_role_ensure(&system, &role).expect_err("privileged");
    assert_eq!(error.code, "postgres.name_conflict");
    role["expected_role"] = json!("t|f|f|f|f");
    let error = postgres_role_ensure(&system, &role).expect_err("wanted flags");
    assert_eq!(error.code, "postgres.name_conflict");
    let state = world.state();
    assert_eq!(state["pg_databases"]["app"], "old");
    assert_eq!(state["pg_roles"]["app"], "t|t|f|f|f");
    assert_eq!(state["pg_databases"]["other"], "other");
    assert_eq!(state["pg_roles"]["other"], "t|f|f|f|f");
    assert!(world
        .calls()
        .iter()
        .all(|call| call.stdin.starts_with("SELECT")));

    database["expected_owner"] = json!("old");
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("transfer"),
        1
    );
    role["expected_role"] = json!("t|t|f|f|f");
    assert_eq!(postgres_role_ensure(&system, &role).expect("correct"), 1);
    let state = world.state();
    assert_eq!(state["pg_databases"]["app"], "owner");
    assert_eq!(state["pg_roles"]["app"], "t|f|f|f|f");
    assert_eq!(state["pg_databases"]["other"], "other");
    assert_eq!(
        postgres_database_ensure(&system, &database).expect("replay"),
        0
    );
    assert_eq!(postgres_role_ensure(&system, &role).expect("replay"), 0);
    assert_eq!(world.state()["pg_databases"]["app"], "owner");
    assert_eq!(
        world
            .calls()
            .iter()
            .filter(|call| call.stdin.starts_with("ALTER DATABASE"))
            .count(),
        1
    );
    assert_eq!(
        world
            .calls()
            .iter()
            .filter(|call| call.stdin.starts_with("ALTER ROLE"))
            .count(),
        1
    );
}

#[test]
fn postgres_refuses_a_fifo_password_file_before_the_client_starts() {
    let world = world(&json!({}));
    let system = system();
    let mut order = order(&world, "app", "present");
    order["owner"] = json!("owner");
    order["password_file"] = json!(crate::mysql_tests::fifo(&world));
    crate::mysql_tests::assert_refused_before_client(
        &world,
        "postgres.password_unreadable",
        move || postgres_database_ensure(&system, &order),
    );
}

#[test]
fn postgres_dumps_a_stable_digest_and_restores_the_named_database() {
    let tables = json!({
        "app": {"widgets": {"columns": [["id", "integer"], ["name", "text"]], "rows": [["1", "a"], ["2", null]]}},
        "other": {"kept": {"columns": [["id", "integer"]], "rows": [["9"]]}}
    });
    let world = world(&json!({"pg_tables": tables}));
    let system = system();
    let before = world.state();
    let path = world.dir.join("app.snap");
    let order = json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(&world),
        "catalog": "postgres", "server": "db", "connection": "db-app", "database": "app",
        "path": path.display().to_string()
    });
    let dumped = postgres_dump(&system, &order).expect("dump");
    let bytes = std::fs::read(&path).expect("snapshot");
    assert_eq!(dumped.sha256, crate::sha256(&bytes));
    assert_eq!(dumped.bytes, u64::try_from(bytes.len()).expect("size"));
    assert_eq!(dumped.changes, 1);
    assert_eq!(postgres_dump(&system, &order).expect("repeat").changes, 0);
    assert!(world.calls().iter().all(|call| {
        call.program == "psql"
            && call.password_matches
            && !call.password_in_argv
            && !call.stdin.contains("INSERT")
            && !call.stdin.contains("DELETE")
            && !call.stdin.contains("DROP")
            && !call.stdin.contains("other")
    }));
    assert_eq!(world.state()["pg_tables"], before["pg_tables"]);
    let calls = world.calls().len();
    let mut mismatch = order.clone();
    mismatch["source"] = json!("app");
    mismatch["sha256"] = json!("0".repeat(64));
    assert_eq!(
        postgres_restore(&system, &mismatch)
            .expect_err("digest")
            .code,
        "postgres.digest_mismatch"
    );
    std::fs::write(world.dir.join("bad.snap"), b"not a snapshot\n").expect("bad");
    let mut corrupt = order.clone();
    corrupt["source"] = json!("app");
    corrupt["path"] = json!(world.dir.join("bad.snap").display().to_string());
    corrupt["sha256"] = json!(crate::sha256(b"not a snapshot\n"));
    assert_eq!(
        postgres_restore(&system, &corrupt)
            .expect_err("corrupt")
            .code,
        "postgres.artifact_corrupt"
    );
    assert_eq!(world.calls().len(), calls);
    let mut restore = order;
    restore["database"] = json!("copy");
    restore["source"] = json!("app");
    restore["sha256"] = json!(dumped.sha256);
    assert_eq!(postgres_restore(&system, &restore).expect("restore"), 1);
    assert_eq!(postgres_restore(&system, &restore).expect("retry"), 0);
    let state = world.state();
    assert_eq!(
        state["pg_tables"]["copy"]["widgets"],
        before["pg_tables"]["app"]["widgets"]
    );
    assert_eq!(state["pg_tables"]["app"], before["pg_tables"]["app"]);
    assert_eq!(state["pg_tables"]["other"], before["pg_tables"]["other"]);
}

fn dump_order(world: &World, database: &str) -> Value {
    json!({
        "host": "127.0.0.1", "port": 5432, "user": "postgres", "password_file": password(world),
        "catalog": "postgres", "server": "db", "connection": "db-app", "database": database,
        "path": world.dir.join("app.snap").display().to_string()
    })
}

fn restore_order(world: &World, database: &str, source: &str, sha: &str) -> Value {
    let mut order = dump_order(world, database);
    order["source"] = json!(source);
    order["sha256"] = json!(sha);
    order
}

#[test]
fn postgres_keeps_zero_rows_an_empty_string_and_null_distinct() {
    let system = system();
    let world = world(&json!({}));
    let mut files = Vec::new();
    for (name, rows) in [
        ("zero", json!([])),
        ("empty", json!([[""]])),
        ("null", json!([[null]])),
    ] {
        put_state(
            &world,
            &json!({"pg_tables": {"app": {"solo": {"columns": [["note", "text"]], "rows": rows}}}}),
        );
        let mut order = dump_order(&world, "app");
        let path = world.dir.join(format!("{name}.snap"));
        order["path"] = json!(path.display().to_string());
        let dumped = postgres_dump(&system, &order).expect(name);
        let bytes = fs::read(&path).expect(name);
        assert_eq!(dumped.sha256, crate::sha256(&bytes));
        let mut restore = order.clone();
        restore["database"] = json!("copy");
        restore["source"] = json!("app");
        restore["sha256"] = json!(dumped.sha256);
        assert_eq!(postgres_restore(&system, &restore).expect(name), 1);
        assert_eq!(world.state()["pg_tables"]["copy"]["solo"]["rows"], rows);
        files.push(bytes);
    }
    assert_ne!(files[0], files[1]);
    assert_ne!(files[1], files[2]);
}

#[test]
fn postgres_dump_reads_one_consistent_snapshot() {
    let world = world(&json!({
        "drift": true,
        "pg_tables": {
            "app": {
                "parent": {"columns": [["id", "integer"]], "rows": [["1"]]},
                "child": {"columns": [["id", "integer"], ["parent_id", "integer"]], "rows": [["1", "1"]]}
            }
        }
    }));
    let system = system();
    let dumped = postgres_dump(&system, &dump_order(&world, "app")).expect("dump");
    let calls = world.calls();
    let pid = calls[0].pid;
    assert!(calls.iter().all(|call| call.pid == pid));
    let order = restore_order(&world, "copy", "app", &dumped.sha256);
    assert_eq!(postgres_restore(&system, &order).expect("restore"), 1);
    let state = world.state();
    assert_eq!(state["pg_tables"]["copy"]["parent"]["rows"], json!([["1"]]));
    assert_eq!(
        state["pg_tables"]["copy"]["child"]["rows"],
        json!([["1", "1"]])
    );
}

#[test]
fn postgres_restore_refuses_a_different_source_or_engine_before_a_client() {
    let world = world(&json!({
        "pg_tables": {"app": {"widgets": {"columns": [["id", "integer"]], "rows": [["1"]]}}}
    }));
    let system = system();
    let dumped = postgres_dump(&system, &dump_order(&world, "app")).expect("dump");
    let text = fs::read_to_string(world.dir.join("app.snap")).expect("snapshot");
    assert!(text.starts_with("DBSNAP 1\n"));
    assert!(!text.contains("ORBIT"));
    let calls = world.calls().len();
    let error = postgres_restore(
        &system,
        &restore_order(&world, "copy", "other", &dumped.sha256),
    )
    .expect_err("source");
    assert_eq!(error.code, "postgres.source_mismatch");
    assert_eq!(world.calls().len(), calls);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines[1] = "mysql".to_owned();
    let rewritten = format!("{}\n", lines.join("\n"));
    let path = world.dir.join("engine.snap");
    fs::write(&path, &rewritten).expect("rewrite");
    let mut order = restore_order(&world, "copy", "app", &crate::sha256(rewritten.as_bytes()));
    order["path"] = json!(path.display().to_string());
    let error = postgres_restore(&system, &order).expect_err("engine");
    assert_eq!(error.code, "postgres.engine_mismatch");
    assert_eq!(world.calls().len(), calls);
}

#[test]
fn postgres_restore_keeps_the_destination_when_a_later_table_fails() {
    let marker = "ROWMARKER9f3a";
    let world = world(&json!({
        "marker": marker,
        "pg_tables": {
            "src": {
                "alpha": {"columns": [["note", "text"]], "rows": [[marker]]},
                "beta": {"columns": [["note", "text"]], "rows": [["beta-new"]]}
            },
            "copy": {
                "alpha": {"columns": [["note", "text"]], "rows": [["original-alpha"]]},
                "beta": {"columns": [["note", "text"]], "rows": [["original-beta"]]}
            }
        }
    }));
    let system = system();
    let dumped = postgres_dump(&system, &dump_order(&world, "src")).expect("dump");
    let mut state = world.state();
    state["fail_insert"] = json!(2);
    put_state(&world, &state);
    let order = restore_order(&world, "copy", "src", &dumped.sha256);
    let error = postgres_restore(&system, &order).expect_err("insert");
    assert_row_text_stays_out(&world, &error, "postgres.restore");
    let state = world.state();
    assert_eq!(
        state["pg_tables"]["copy"]["alpha"]["rows"],
        json!([["original-alpha"]])
    );
    assert_eq!(
        state["pg_tables"]["copy"]["beta"]["rows"],
        json!([["original-beta"]])
    );
    let mut state = world.state();
    state.as_object_mut().expect("state").remove("fail_insert");
    put_state(&world, &state);
    assert_eq!(postgres_restore(&system, &order).expect("retry"), 1);
    assert_eq!(
        world.state()["pg_tables"]["copy"]["alpha"]["rows"],
        json!([[marker]])
    );
    assert_eq!(
        world.state()["pg_tables"]["copy"]["beta"]["rows"],
        json!([["beta-new"]])
    );
}

#[test]
fn postgres_round_trips_integer_boolean_timestamp_text_and_null() {
    let rows = json!([
        ["7", "t", "2024-03-01 04:05:06.000000", "hello"],
        [null, null, null, null]
    ]);
    let columns = json!([
        ["n", "integer"],
        ["flag", "boolean"],
        ["when", "timestamp without time zone"],
        ["label", "text"]
    ]);
    let world =
        world(&json!({"pg_tables": {"app": {"kinds": {"columns": columns, "rows": rows}}}}));
    let system = system();
    let dumped = postgres_dump(&system, &dump_order(&world, "app")).expect("dump");
    assert!(world
        .calls()
        .iter()
        .any(|call| call.stdin.contains("CAST(convert_from")
            || call.stdin.contains("encode(convert_to")));
    let order = restore_order(&world, "copy", "app", &dumped.sha256);
    assert_eq!(postgres_restore(&system, &order).expect("restore"), 1);
    assert_eq!(world.state()["pg_tables"]["copy"]["kinds"]["rows"], rows);
    assert!(world
        .calls()
        .iter()
        .any(|call| call.stdin.contains("AS integer")
            && call.stdin.contains("AS boolean")
            && call.stdin.contains("AS timestamp without time zone")));
    assert!(world.calls().iter().all(|call| {
        call.argv.iter().any(|arg| arg == "--set=VERBOSITY=verbose")
            && call
                .argv
                .iter()
                .all(|arg| !arg.starts_with("--pset=verbosity"))
    }));
}

#[test]
fn postgres_names_public_and_leaves_an_earlier_schema_alone() {
    let world = world(&json!({
        "search_path": ["earlier", "public"],
        "pg_tables": {"app": {"widgets": {"columns": [["id", "integer"]], "rows": [["1"]]}}},
        "pg_neighbors": {"app": {"earlier": {"widgets": {"columns": [["id", "integer"]], "rows": [["9"]]}}}}
    }));
    let system = system();
    let dumped = postgres_dump(&system, &dump_order(&world, "app")).expect("dump");
    assert!(world
        .calls()
        .iter()
        .all(|call| { !call.stdin.contains("widgets") || call.stdin.contains("public") }));
    let mut state = world.state();
    state["pg_tables"]["app"]["widgets"]["rows"] = json!([["3"]]);
    put_state(&world, &state);
    let order = restore_order(&world, "app", "app", &dumped.sha256);
    assert_eq!(postgres_restore(&system, &order).expect("restore"), 1);
    let state = world.state();
    assert_eq!(state["pg_tables"]["app"]["widgets"]["rows"], json!([["1"]]));
    assert_eq!(
        state["pg_neighbors"]["app"]["earlier"]["widgets"]["rows"],
        json!([["9"]])
    );
}

#[test]
fn postgres_refuses_a_schema_a_snapshot_cannot_restore() {
    let cases = [
        json!({"columns": [["id", "integer"]], "rows": [["1"]], "constraints": 1}),
        json!({"columns": [["id", "integer"]], "rows": [["1"]], "indexes": 1}),
        json!({"columns": [["name", "character varying", {"max_length": 20}]], "rows": [["a"]]}),
        json!({"columns": [["id", "integer", {"default": "0"}]], "rows": []}),
        json!({"columns": [["id", "integer", {"identity": true}]], "rows": []}),
        json!({"columns": [["id", "integer", {"generated": "ALWAYS"}]], "rows": []}),
        json!({"columns": [["when", "timestamp without time zone", {"datetime_precision": "3"}]], "rows": []}),
        json!({"columns": [["n", "integer", {"domain": "posint"}]], "rows": []}),
    ];
    for table in cases {
        let world = world(&json!({"pg_tables": {"app": {"widgets": table}}}));
        let system = system();
        let error = postgres_dump(&system, &dump_order(&world, "app")).expect_err("schema");
        assert_eq!(error.code, "postgres.schema_unsupported", "{table}");
        assert!(!world.dir.join("app.snap").exists(), "{table}");
    }
}

#[test]
fn postgres_refuses_an_integer_domain_reported_as_integer() {
    let world = world(&json!({
        "pg_tables": {"app": {"widgets": {"columns": [["n", "integer", {"domain": "posint"}]], "rows": []}}}
    }));
    let system = system();
    let error = postgres_dump(&system, &dump_order(&world, "app")).expect_err("domain");
    assert_eq!(error.code, "postgres.schema_unsupported");
    assert!(!world.dir.join("app.snap").exists());
    assert!(world
        .calls()
        .iter()
        .any(|call| call.stdin.contains("domain_name")));
}

#[test]
fn postgres_restore_refuses_the_same_database_on_another_server() {
    let world = world(&json!({
        "pg_tables": {"app": {"widgets": {"columns": [["id", "integer"]], "rows": [["1"]]}}}
    }));
    let system = system();
    let mut alpha = dump_order(&world, "app");
    alpha["server"] = json!("alpha");
    alpha["connection"] = json!("alpha-app");
    let mut beta = dump_order(&world, "app");
    beta["server"] = json!("beta");
    beta["connection"] = json!("beta-app");
    beta["path"] = json!(world.dir.join("beta.snap").display().to_string());
    let dumped_beta = postgres_dump(&system, &beta).expect("beta");
    assert_ne!(
        postgres_dump(&system, &alpha).expect("alpha").sha256,
        dumped_beta.sha256
    );
    let calls = world.calls().len();
    let mut crossed = restore_order(&world, "copy", "app", &dumped_beta.sha256);
    crossed["server"] = json!("alpha");
    crossed["connection"] = json!("alpha-app");
    crossed["path"] = beta["path"].clone();
    let error = postgres_restore(&system, &crossed).expect_err("server");
    assert_eq!(error.code, "postgres.source_mismatch");
    assert_eq!(world.calls().len(), calls);
    crossed["connection"] = json!("beta-app");
    crossed["server"] = json!("beta");
    assert_eq!(postgres_restore(&system, &crossed).expect("beta"), 1);
}
