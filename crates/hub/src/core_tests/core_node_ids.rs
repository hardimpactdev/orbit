//! `2026_12_28_990000_node_ids` on a database with the tables of every extension: each record that named a node holds its
//! identity, what cannot mean one node stops the upgrade, and the way back returns every row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use laravel::config::Env;
use orbit_hub_core::db::{hub_names, node_ids::upgrade};
use orbit_hub_core::node_id::NodeId;
use rusqlite::{Connection, types::Value};

use crate::app;

const AT: &str = "2026-12-18 00:00:00+00:00";
const BEFORE: &str = "2026-12-17 00:00:00+00:00";

/// What replication made and has yet to remove, as its source and its destination are named.
fn replica_plan(source: &str, destination: &str) -> String {
    format!(
        r#"{{"generation":"0190a000-0000-4000-8000-000000000042","source":"{source}","destination":"{destination}","instance_id":42,"snapshot":"seed-abc1234","source_ip":"192.168.10.1","destination_ip":null,"port":8444,"nested":null}}"#
    )
}

/// Every column without a foreign key that names a node, other than the activity log.
const PLAIN: [(&str, &str); 22] = [
    ("analytics_runtime", "node"),
    ("analytics_stack", "node"),
    ("capacity_reservations", "node"),
    ("ci_scaleset_macos_assignments", "node"),
    ("ci_scaleset_macos_sets", "node"),
    ("ci_scaleset_proofs", "node"),
    ("conn_environments", "node"),
    ("conn_observations_taken", "node"),
    ("conn_port_reservations", "node"),
    ("github_oauth_states", "caller_node"),
    ("instance_replicas", "source"),
    ("metrics_stack", "node"),
    ("operations", "node"),
    ("private_dns_records", "requester"),
    ("task_instances", "host"),
    ("task_project_runners", "node"),
    ("task_retries", "node"),
    ("task_start_failovers", "node"),
    ("task_submissions", "caller"),
    ("tasks", "runner_node"),
    ("upcloud_changes", "node"),
    ("vpn", "hub_node"),
];

fn open(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    db
}

fn texts(db: &Connection, query: &str) -> Vec<String> {
    db.prepare(query)
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Each key that leads to `nodes.<column>`, also through another table's, as table, column and what a delete does.
fn keys(db: &Connection, column: &str) -> BTreeSet<(String, String, String)> {
    db.prepare(
        "WITH RECURSIVE
           keys (tbl, col, parent, target, gone) AS (
             SELECT m.name, p.\"from\", p.\"table\", p.\"to\", p.on_delete
             FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) p WHERE m.type = 'table'),
           leading (tbl, col, gone) AS (
             VALUES ('nodes', ?1, '')
             UNION
             SELECT keys.tbl, keys.col, keys.gone FROM keys JOIN leading ON keys.parent = leading.tbl
               AND keys.target = leading.col)
         SELECT tbl, col, gone FROM leading WHERE tbl <> 'nodes'",
    )
    .unwrap()
    .query_map([column], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

/// Writes one row that names node `n1` into every table that can name one, and the rows those need.
struct Seed<'a> {
    db: &'a Connection,
    names: BTreeSet<(String, String)>,
    done: BTreeSet<String>,
}

impl Seed<'_> {
    fn value(
        &mut self,
        table: &str,
        column: &str,
        kind: &str,
        parent: Option<&(String, String)>,
    ) -> Value {
        let text = |text: &str| Value::Text(text.into());
        if self.names.contains(&(table.into(), column.into())) {
            return text("n1");
        }
        match (table, column) {
            ("conn_node_held_sessions", "status") => return text("held"),
            ("project_document_entries", "kind") => return text("folder"),
            ("tool_preferences", "platform") => return text("linux"),
            _ => {}
        }
        if column == "id" && kind == "INTEGER" {
            return Value::Integer(1);
        }
        if let Some((parent, target)) = parent {
            self.table(parent);
            return self
                .db
                .query_row(&format!("SELECT \"{target}\" FROM \"{parent}\""), [], |r| {
                    r.get(0)
                })
                .unwrap();
        }
        match column {
            "expires_at" => text("2999-01-01 00:00:00+00:00"),
            "kind" => text("record"),
            // Seconds, half a day after [`AT`].
            "recorded_at" => Value::Integer(1_797_595_200),
            _ if column.ends_with("_at") && kind == "TEXT" => text(AT),
            _ if kind == "INTEGER" => Value::Integer(1),
            _ => text(column),
        }
    }

    fn table(&mut self, table: &str) {
        if !self.done.insert(table.to_owned()) {
            return;
        }
        let parents: BTreeMap<String, (String, String)> = self
            .db
            .prepare(
                "SELECT \"from\", \"table\", ifnull(\"to\", 'id') FROM pragma_foreign_key_list(?1)",
            )
            .unwrap()
            .query_map([table], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let columns: Vec<(String, String, bool)> = self
            .db
            .prepare("SELECT name, type, (\"notnull\" OR pk) AND dflt_value IS NULL FROM pragma_table_info(?1)")
            .unwrap()
            .query_map([table], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let (mut names, mut values) = (Vec::new(), Vec::new());
        for (column, kind, needed) in columns {
            let named = self.names.contains(&(table.into(), column.clone()));
            let owned = table == "schedules" && matches!(&*column, "working_directory" | "user");
            if needed || named || owned {
                values.push(self.value(table, &column, &kind, parents.get(&column)));
                names.push(format!("\"{column}\""));
            }
        }
        let places = vec!["?"; values.len()].join(", ");
        self.db
            .execute(
                &format!(
                    "INSERT INTO \"{table}\" ({}) VALUES ({places})",
                    names.join(", ")
                ),
                rusqlite::params_from_iter(values),
            )
            .unwrap_or_else(|err| panic!("{table}: {err}"));
    }
}

/// A database as the release before the identities left it, made once: node `n1` at `10.44.0.5` is named in every record
/// that can name one, and node `n2` in none. An earlier node had the name `again`.
fn former(path: &Path) {
    static FORMER: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        laravel::testing::__run(hub(&path).scope(async || {
            app::migrate_without(&[hub_names::MIGRATION]).await.unwrap();
            app::to_present_names().await.unwrap();
            laravel::db::default_connection().unwrap().close().await;
        }));
        let db = open(&path);
        db.execute_batch(&format!(
            "INSERT INTO nodes (name, host, wireguard_ip, created_at) VALUES
                ('n1', '10.44.0.5', '10.44.0.5', '{AT}'), ('n2', '10.44.0.6', '10.44.0.6', '{AT}'),
                ('again', '10.44.0.8', '10.44.0.8', '{AT}');"
        ))
        .unwrap();
        let names = keys(&db, "name")
            .into_iter()
            .map(|(table, column, _)| (table, column))
            .chain(PLAIN.map(|(table, column)| (table.to_owned(), column.to_owned())))
            .collect::<BTreeSet<_>>();
        let mut seed = Seed {
            db: &db,
            names: names.clone(),
            done: BTreeSet::new(),
        };
        for (table, _) in &names {
            // A node being removed takes no more records.
            if table != "node_removals" {
                seed.table(table);
            }
        }
        seed.table("node_removals");
        db.execute_batch(&format!(
            "UPDATE operations SET params = '{{}}', created_at = '{AT}';
             INSERT INTO operations (id, node, kind, params, status, created_at) VALUES
                ('many', '*', 'node.converge', '{{\"nodes\":[\"n1\",\"n2\"],\"full\":true}}', 'queued', '{AT}'),
                ('move', 'n2', 'node.role_relocate', '{{\"role\":\"bus\",\"from\":\"n1\"}}', 'running', '{AT}'),
                ('copy', 'n1', 'instance.transfer', '{{\"source\":\"n1\",\"destination\":\"n2\",\"worker_node\":null}}', 'running', '{AT}'),
                ('hold', 'n1', 'conn.session_hold', '{{\"consumer\":\"n2\",\"consumer_identity\":\"10.44.0.6 {AT}\"}}', 'running', '{AT}'),
                ('rule', 'n1', 'firewall.allow', '{{\"source\":\"n2\"}}', 'succeeded', '{AT}'),
                ('gone', 'ghost', 'node.remove', '{{\"node\":\"ghost\"}}', 'succeeded', '{AT}'),
                ('earlier', 'again', 'node.role_relocate', '{{\"from\":\"n2\"}}', 'failed', '{BEFORE}');
             INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, operation_id, created_at) VALUES
                ('10.44.0.5 {AT}', 's', 'node', 'f', 'copy', '{AT}'),
                ('10.44.0.5 {AT} instance 42', 's', 'instance', 'f', 'copy', '{AT}'),
                ('10.44.0.5 {BEFORE}', 's', 'former', 'f', 'copy', '{BEFORE}'),
                ('10.44.0.5 {BEFORE} instance 42', 's', 'former-instance', 'f', 'copy', '{BEFORE}'),
                ('10.44.0.5 {AT} instance x', 's', 'no-instance', 'f', 'copy', '{AT}'),
                ('hub', 's', 'hub', 'f', 'copy', '{AT}');
             INSERT INTO cluster_idempotency_keys (caller, scope, key, fingerprint, response)
                VALUES ('10.44.0.6 {AT}', 's', 'k', 'f', '{{}}');
             INSERT INTO annotation_requests (caller, key, fingerprint, capture_environment_id, capture_id, created_at)
                VALUES ('10.44.0.5 {AT} instance 7', 'k', 'f', 'e', 'c', '{AT}');
             INSERT INTO activities (request_id, command, method, path, status, caller_node, target_node, created_at)
                VALUES ('r', 'c', 'GET', '/', 'ok', 'n1', 'n1', '{AT}');
             INSERT INTO instance_replica_resources (generation, staging, plan) VALUES
                ('0190a000-0000-4000-8000-000000000042', 1, '{plan}'),
                ('root-stage:[42,\"n1\",\"n2\"]', 0, '{plan}');
             UPDATE sqlite_sequence SET seq = 90 WHERE name = 'tools';
             PRAGMA journal_mode = DELETE;",
            plan = replica_plan("n1", "n2"),
        ))
        .unwrap();
        assert!(texts(&db, "SELECT \"table\" FROM pragma_foreign_key_check").is_empty());
        drop(db);
        std::fs::read(&path).unwrap()
    });
    std::fs::write(path, &*FORMER).unwrap();
}

fn hub(path: &Path) -> laravel::Application {
    app::configure(
        "127.0.0.1:8080",
        Env::from_iter([(
            "APP_KEY",
            "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
        )]),
        app::sqlite(path.to_str().unwrap()),
    )
    .create()
}

/// Starts the Hub's upgrade on `path`, as a deploy or a restart does.
fn start(path: &Path) -> Result<(), String> {
    laravel::testing::__run(hub(path).scope(async || {
        let result = app::migrate().await.map_err(|err| format!("{err:?}"));
        laravel::db::default_connection().unwrap().close().await;
        result
    }))
}

/// Goes back to the release before, as a deploy that does not stay does.
fn undo(path: &Path) {
    laravel::testing::__run(hub(path).scope(async || {
        let connection = laravel::db::default_connection().unwrap();
        connection
            .schema()
            .without_foreign_key_constraints(async |tx| {
                upgrade::undo(tx).await?;
                tx.query("DELETE FROM migrations WHERE migration = ?1")
                    .bind(upgrade::MIGRATION)
                    .statement()
                    .await
                    .map(drop)
            })
            .await
            .unwrap();
        connection.close().await;
    }));
}

/// Every row of every table, and every index, view and trigger.
fn contents(db: &Connection) -> BTreeMap<String, Vec<String>> {
    let mut all: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for table in texts(
        db,
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE '%_search%'",
    ) {
        // Each start of an upgrade takes new IDs for the migrations it records.
        let counted = match table.as_str() {
            "sqlite_sequence" => " WHERE name <> 'migrations'",
            _ => "",
        };
        let mut rows = db
            .prepare(&format!("SELECT * FROM \"{table}\"{counted}"))
            .unwrap();
        let columns = rows.column_count();
        let mut rows: Vec<String> = rows
            .query_map([], |row| {
                (0..columns)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap()
            .map(|row| format!("{:?}", row.unwrap()))
            .collect();
        rows.sort();
        all.insert(table, rows);
    }
    all.insert(
        "the schema".into(),
        texts(
            db,
            "SELECT type || ' ' || name || ' ' || ifnull(sql, '-') FROM sqlite_schema
             WHERE type <> 'table' ORDER BY 1",
        ),
    );
    all
}

#[test]
fn every_record_moves_to_the_identity_of_its_node_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    former(&path);
    let (before, keyed) = (contents(&open(&path)), keys(&open(&path), "name"));
    assert_eq!(keyed.len(), 41, "the keys that lead to a node");

    start(&path).unwrap();
    let db = open(&path);
    let [n1, n2] = ["n1", "n2"].map(|name| {
        let id = texts(&db, &format!("SELECT id FROM nodes WHERE name = '{name}'"));
        id[0].parse::<NodeId>().unwrap().to_string()
    });
    assert_ne!(n1, n2);
    assert!(keys(&db, "name").is_empty(), "nothing is keyed by a name");
    assert_eq!(keys(&db, "id"), keyed, "each key keeps what a delete does");
    assert!(texts(&db, "SELECT \"table\" FROM pragma_foreign_key_check").is_empty());
    for (table, column) in keyed
        .iter()
        .map(|(table, column, _)| (table.as_str(), column.as_str()))
        .chain(
            PLAIN
                .into_iter()
                .filter(|(table, _)| *table != "operations"),
        )
    {
        assert_eq!(
            texts(&db, &format!("SELECT \"{column}\" FROM \"{table}\"")),
            std::slice::from_ref(&n1),
            "{table}.{column}"
        );
    }
    assert_eq!(
        texts(
            &db,
            "SELECT id || ' ' || node || ' ' || params FROM operations WHERE id <> 'id' ORDER BY rowid"
        ),
        [
            format!("many * {{\"nodes\":[\"{n1}\",\"{n2}\"],\"full\":true}}"),
            format!("move {n2} {{\"role\":\"bus\",\"from\":\"{n1}\"}}"),
            format!(
                "copy {n1} {{\"source\":\"{n1}\",\"destination\":\"{n2}\",\"worker_node\":null}}"
            ),
            format!("hold {n1} {{\"consumer\":\"{n2}\",\"consumer_identity\":\"{n2}\"}}"),
            format!("rule {n1} {{\"source\":\"n2\"}}"),
            // A node that was gone, and an Operation from before today's node of that name.
            "gone ghost {\"node\":\"ghost\"}".into(),
            "earlier again {\"from\":\"n2\"}".into(),
        ]
    );
    assert_eq!(
        texts(
            &db,
            "SELECT key || ' ' || caller FROM operation_idempotency_keys ORDER BY rowid"
        ),
        [
            format!("node {n1}"),
            format!("instance {n1} instance 42"),
            // Another node had the address before.
            format!("former 10.44.0.5 {BEFORE}"),
            format!("former-instance 10.44.0.5 {BEFORE} instance 42"),
            format!("no-instance 10.44.0.5 {AT} instance x"),
            "hub hub".into(),
        ]
    );
    let plan = replica_plan(&n1, &n2);
    assert_eq!(
        texts(
            &db,
            "SELECT generation || ' ' || plan FROM instance_replica_resources ORDER BY rowid"
        ),
        [
            format!("0190a000-0000-4000-8000-000000000042 {plan}"),
            format!("root-stage:[42,\"{n1}\",\"{n2}\"] {plan}"),
        ]
    );
    assert_eq!(
        texts(&db, "SELECT caller FROM cluster_idempotency_keys"),
        [n2]
    );
    assert_eq!(
        texts(&db, "SELECT caller FROM annotation_requests"),
        [format!("{n1} instance 7")]
    );
    assert_eq!(
        texts(
            &db,
            "SELECT caller_node || ' ' || target_node FROM activities"
        ),
        ["n1 n1"]
    );
    assert_eq!(
        texts(
            &db,
            "SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name = 'tools'"
        ),
        ["90"],
        "no Tool gets an ID a deleted one had"
    );

    let upgraded = contents(&db);
    start(&path).unwrap();
    assert_eq!(contents(&db), upgraded, "a restart changes nothing");
    drop(db);

    undo(&path);
    let returned = contents(&open(&path));
    for (table, rows) in &before {
        assert_eq!(&returned[table], rows, "{table}");
    }
    assert_eq!(returned.len(), before.len());
    start(&path).unwrap();
}

/// What still decides something and can mean no single node of today stops the upgrade before it changes anything.
#[test]
fn a_reference_that_means_no_single_node_stops_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (statement, reason)) in [
        ("UPDATE vpn SET hub_node = 'ghost'", "vpn.hub_node names node \"ghost\""),
        ("UPDATE private_dns_records SET requester = 'ghost'", "private_dns_records.requester"),
        ("UPDATE metrics_stack SET node = 'ghost'", "metrics_stack.node"),
        ("UPDATE analytics_stack SET node = 'ghost'", "analytics_stack.node"),
        ("UPDATE task_project_runners SET node = 'ghost'", "task_project_runners.node"),
        ("UPDATE conn_environments SET node = 'ghost'", "conn_environments.node"),
        ("UPDATE conn_port_reservations SET node = 'ghost'", "conn_port_reservations.node"),
        ("UPDATE instance_replicas SET source = 'ghost'", "instance_replicas.source"),
        ("UPDATE task_instances SET host = 'ghost', slot_taken_at = 't'", "task_instances.host"),
        ("UPDATE task_retries SET node = 'ghost'", "task_retries.node"),
        ("UPDATE task_start_failovers SET node = 'ghost'", "task_start_failovers.node"),
        ("UPDATE tasks SET runner_node = 'ghost'", "tasks.runner_node"),
        ("UPDATE github_oauth_states SET caller_node = 'ghost'", "github_oauth_states.caller_node"),
        ("UPDATE ci_scaleset_proofs SET node = 'ghost'", "ci_scaleset_proofs.node"),
        ("UPDATE ci_scaleset_macos_sets SET node = 'ghost'", "ci_scaleset_macos_sets.node"),
        ("UPDATE ci_scaleset_macos_assignments SET node = 'ghost'", "ci_scaleset_macos_assignments.node"),
        (
            "UPDATE capacity_reservations SET node = 'ghost', operation_id = 'copy'",
            "capacity_reservations.node",
        ),
        // Made for an earlier node of the same name.
        (
            "UPDATE conn_port_reservations SET created_at = '2026-12-17 00:00:00+00:00'",
            "conn_port_reservations.node",
        ),
        ("UPDATE operations SET node = 'ghost' WHERE id = 'copy'", "operations.node"),
        (
            "UPDATE operations SET created_at = '2026-12-17 00:00:00+00:00' WHERE id = 'copy'",
            "operations.node",
        ),
        (
            "UPDATE operations SET params = '{\"nodes\":[\"n1\",\"ghost\"]}' WHERE id = 'many'",
            "open Operation many names node \"ghost\"",
        ),
        (
            "UPDATE operations SET params = '{\"role\":\"bus\",\"from\":\"ghost\"}' WHERE id = 'move'",
            "open Operation move",
        ),
        (
            "UPDATE operations SET params = '{\"source\":\"n1\",\"destination\":\"ghost\"}' WHERE id = 'copy'",
            "open Operation copy",
        ),
        (
            "UPDATE operations SET params = '{\"worker_node\":\"ghost\"}' WHERE id = 'copy'",
            "open Operation copy",
        ),
        // The address, or the time, of another node; or the right pair of a node that is not the consumer.
        (
            "UPDATE operations SET params = json_set(params, '$.consumer_identity', '10.44.0.9 2026-12-18 00:00:00+00:00')
             WHERE id = 'hold'",
            "the consumer of open Operation hold",
        ),
        (
            "UPDATE operations SET params = json_set(params, '$.consumer_identity', '10.44.0.6 2026-12-17 00:00:00+00:00')
             WHERE id = 'hold'",
            "the consumer of open Operation hold",
        ),
        (
            "UPDATE operations SET params = json_set(params, '$.consumer_identity', '10.44.0.5 2026-12-18 00:00:00+00:00')
             WHERE id = 'hold'",
            "the consumer of open Operation hold",
        ),
        // Two nodes whose names one selector finds.
        (
            "INSERT INTO nodes (name, host, created_at) VALUES ('N1', 'h', '2026-12-18 00:00:00+00:00')",
            "UNIQUE constraint failed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        let db = open(&path);
        assert!(db.execute(statement, []).unwrap() > 0, "{statement}");
        let before = contents(&db);
        for _ in 0..2 {
            let refused = start(&path).unwrap_err();
            assert!(refused.contains(reason), "{statement}: {refused}");
            assert_eq!(contents(&db), before, "{statement}");
        }
    }
}

/// A node `new` that came after every record of [`former`]. No node is being removed: nothing moves off one that is.
const NEW: &str = "DELETE FROM node_removals;
    INSERT INTO nodes (name, host, created_at) VALUES ('new', 'h', '2026-12-20 00:00:00+00:00');";

/// A Conn Server that moved with its Instance, and a task that got its Mac later, are older than their node. What shows
/// that they were assigned to it since moves them.
#[test]
fn a_record_that_moved_to_a_younger_node_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (moved, records)) in [
        // As a transfer leaves the two, and by the Instance alone.
        (
            "UPDATE instances SET node = 'new', updated_at = '2026-12-21 00:00:00+00:00';
             UPDATE conn_environments SET node = 'new', updated_at = '2026-12-21 00:00:00+00:00';",
            &["conn_environments.node"][..],
        ),
        (
            "UPDATE instances SET node = 'new'; UPDATE conn_environments SET node = 'new';",
            &["conn_environments.node"],
        ),
        // As task:update, a slot, a retry and a failed copy leave a task from before the node.
        (
            "UPDATE tasks SET runner_node = 'new', updated_at = '2026-12-21 00:00:00+00:00';
             UPDATE task_instances SET host = 'new', slot_taken_at = '2026-12-21 00:00:00+00:00';
             UPDATE task_retries SET node = 'new', next_at = '2026-12-21 00:00:00+00:00';
             UPDATE task_start_failovers SET node = 'new', failed_at = '2026-12-21 00:00:00+00:00';",
            &[
                "tasks.runner_node",
                "task_instances.host",
                "task_retries.node",
                "task_start_failovers.node",
            ],
        ),
        // The task's Instance runs there, also when an earlier node had the name.
        (
            "UPDATE instances SET node = 'new';
             UPDATE conn_environments SET node = 'new';
             UPDATE tasks SET runner_node = 'new';
             UPDATE task_instances SET host = 'new', instance_id = (SELECT id FROM instances);
             UPDATE task_retries SET node = 'new';
             INSERT INTO operations (id, node, kind, params, status, created_at)
                VALUES ('removed', 'new', 'node.remove', '{}', 'succeeded', '2026-12-19 00:00:00+00:00');",
            &[
                "conn_environments.node",
                "tasks.runner_node",
                "task_instances.host",
                "task_retries.node",
            ],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        let db = open(&path);
        db.execute_batch(&format!("{NEW}{moved}")).unwrap();
        start(&path).unwrap();
        let new = texts(&db, "SELECT id FROM nodes WHERE name = 'new'");
        for record in records {
            let (table, column) = record.split_once('.').unwrap();
            assert_eq!(
                texts(&db, &format!("SELECT {column} FROM {table}")),
                new,
                "{record}: {moved}"
            );
        }
        let upgraded = contents(&db);
        start(&path).unwrap();
        assert_eq!(contents(&db), upgraded, "a restart changes nothing");
    }
}

/// Nothing shows that these came after the node: they are from before it, or another node had the name.
#[test]
fn a_record_from_before_a_younger_node_stops_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (statement, record)) in [
        ("UPDATE conn_environments SET node = 'new';", "conn_environments.node"),
        ("UPDATE tasks SET runner_node = 'new';", "tasks.runner_node"),
        (
            "UPDATE task_instances SET host = 'new', slot_taken_at = '2026-12-19 00:00:00+00:00';",
            "task_instances.host",
        ),
        ("UPDATE task_retries SET node = 'new';", "task_retries.node"),
        ("UPDATE task_start_failovers SET node = 'new';", "task_start_failovers.node"),
        (
            "UPDATE tasks SET runner_node = 'new', updated_at = '2026-12-21 00:00:00+00:00';
             INSERT INTO operations (id, node, kind, params, status, created_at)
                VALUES ('removed', 'new', 'node.remove', '{}', 'succeeded', '2026-12-19 00:00:00+00:00');",
            "tasks.runner_node",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        let db = open(&path);
        db.execute_batch(&format!("{NEW}{statement}")).unwrap();
        let before = contents(&db);
        let refused = start(&path).unwrap_err();
        assert!(
            refused.contains(&format!("{record} names node \"new\"")),
            "{statement}: {refused}"
        );
        assert_eq!(contents(&db), before, "{statement}");
    }
}

/// A record without a time, and a sign-in from before its node came, stop the upgrade when an earlier node had the name:
/// a node that took it would get a Mac hint, what the Metrics node may read, or a sign-in that is not its own.
#[test]
fn a_record_that_an_earlier_node_may_have_left_stops_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (statement, record)) in [
        ("UPDATE task_project_runners SET node = 'again'", "task_project_runners.node"),
        ("UPDATE metrics_stack SET node = 'again'", "metrics_stack.node"),
        ("UPDATE analytics_stack SET node = 'again'", "analytics_stack.node"),
        ("UPDATE instance_replicas SET source = 'again'", "instance_replicas.source"),
        ("UPDATE private_dns_records SET requester = 'again'", "private_dns_records.requester"),
        // Started at 23:59:59 on the day before the node came, and not over yet.
        (
            "UPDATE nodes SET created_at = '2999-01-01 00:00:00+00:00' WHERE name = 'again';
             UPDATE github_oauth_states SET caller_node = 'again', expires_at = '2999-01-01 00:09:59+00:00'",
            "github_oauth_states.caller_node",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        let db = open(&path);
        db.execute_batch(statement).unwrap();
        let before = contents(&db);
        let refused = start(&path).unwrap_err();
        assert!(
            refused.contains(&format!("{record} names node \"again\"")),
            "{statement}: {refused}"
        );
        assert_eq!(contents(&db), before, "{statement}");
    }
}

/// What the deployment has on the node, or the time of the sign-in, shows that the node is today's.
#[test]
fn a_record_of_a_reused_name_follows_the_node_it_is_shown_to_mean() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (statement, table, column)) in [
        (
            "UPDATE routes SET node = 'again';
             UPDATE metrics_stack SET node = 'again', route_id = (SELECT id FROM routes);",
            "metrics_stack",
            "node",
        ),
        (
            "UPDATE processes SET node = 'again', name = 'metrics-grafana-' || (SELECT deployment FROM metrics_stack);
             UPDATE metrics_stack SET node = 'again';",
            "metrics_stack",
            "node",
        ),
        (
            "UPDATE processes SET node = 'again', name = 'analytics-plausible-' || (SELECT deployment FROM analytics_stack);
             UPDATE analytics_stack SET node = 'again';
             UPDATE analytics_runtime SET node = 'again';",
            "analytics_runtime",
            "node",
        ),
        (
            "UPDATE nodes SET created_at = '2999-01-01 00:00:00+00:00' WHERE name = 'again';
             UPDATE github_oauth_states SET caller_node = 'again', expires_at = '2999-01-01 00:10:01+00:00';",
            "github_oauth_states",
            "caller_node",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        let db = open(&path);
        db.execute_batch(&format!("DELETE FROM node_removals; {statement}")).unwrap();
        start(&path).unwrap();
        assert_eq!(
            texts(&db, &format!("SELECT {column} FROM {table}")),
            texts(&db, "SELECT id FROM nodes WHERE name = 'again'"),
            "{statement}"
        );
    }
}

/// The Mac in the encrypted spec of a Project schedule moves like a task's, and back.
#[test]
fn the_mac_of_a_project_schedule_moves_with_its_encrypted_spec() {
    let dir = tempfile::tempdir().unwrap();
    let schedule = |path: &Path, node: &str, updated: &str| {
        laravel::testing::__run(hub(path).scope(async || {
            let spec = serde_json::json!({"calendar": "hourly", "title": "t", "brief": "b", "objectives": [],
                "runner": {"node": node, "vm_template": "base"}, "mode": "automated"});
            orbit_hub_core::db::sql(
                "INSERT INTO project_schedules (id, project_id, name, environments, spec, target_kind, created_at, updated_at)
                 VALUES ('schedule', (SELECT id FROM projects), 'nightly', '[]', ?1, 'task', ?2, ?3)",
            )
            .unwrap()
            .bind(orbit_hub_core::db::encrypt(spec).await.unwrap())
            .bind(BEFORE)
            .bind(updated)
            .statement()
            .await
            .unwrap();
            laravel::db::default_connection().unwrap().close().await;
        }));
    };
    let stored = |path: &Path| -> String {
        laravel::testing::__run(hub(path).scope(async || {
            let row =
                orbit_hub_core::db::sql("SELECT spec FROM project_schedules WHERE id = 'schedule'")
                    .unwrap()
                    .select_one()
                    .await
                    .unwrap()
                    .unwrap();
            let spec = orbit_hub_core::db::secret_map(&row, 0).unwrap();
            laravel::db::default_connection().unwrap().close().await;
            spec["runner"]["node"].as_str().unwrap().to_owned()
        }))
    };
    let path = dir.path().join("moves.db");
    former(&path);
    schedule(&path, "n1", AT);
    start(&path).unwrap();
    assert_eq!(
        [stored(&path)],
        *texts(&open(&path), "SELECT id FROM nodes WHERE name = 'n1'")
    );
    undo(&path);
    assert_eq!(stored(&path), "n1");
    // Nobody has the name, an earlier node may be meant, and an earlier one must be.
    for (number, (node, updated)) in [("ghost", AT), ("again", AT), ("n1", BEFORE)]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        former(&path);
        schedule(&path, node, updated);
        let refused = start(&path).unwrap_err();
        assert!(
            refused.contains(&format!(
                "the runner of Project schedule schedule names node \"{node}\""
            )),
            "{refused}"
        );
        assert_eq!(stored(&path), node);
    }
}

/// What only records the past keeps a name nobody has, and does not stop the upgrade.
#[test]
fn what_records_the_past_keeps_the_name_of_a_node_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    former(&path);
    let db = open(&path);
    db.execute_batch(
        "UPDATE tasks SET status = 'completed', runner_node = 'ghost';
         UPDATE task_retries SET node = 'ghost';
         UPDATE task_start_failovers SET node = 'ghost';
         UPDATE task_instances SET host = 'ghost', instance_id = NULL;
         UPDATE task_submissions SET caller = 'ghost';
         UPDATE upcloud_changes SET node = 'ghost';
         UPDATE capacity_reservations SET node = 'ghost';
         UPDATE ci_scaleset_proofs SET node = 'ghost', phase = 'cleaned';
         UPDATE github_oauth_states SET caller_node = 'ghost', expires_at = '2026-12-01 00:00:00+00:00';
         INSERT INTO vpn_peers VALUES ('peer', '10.44.0.20', 'k', 't');
         UPDATE private_dns_records SET requester = 'peer';",
    )
    .unwrap();
    start(&path).unwrap();
    for (table, column) in PLAIN {
        let kept = match table {
            "tasks"
            | "task_retries"
            | "task_start_failovers"
            | "task_instances"
            | "task_submissions"
            | "upcloud_changes"
            | "capacity_reservations"
            | "ci_scaleset_proofs"
            | "github_oauth_states" => "ghost",
            // A VPN peer has a name and is no node yet.
            "private_dns_records" => "peer",
            _ => continue,
        };
        assert_eq!(
            texts(&db, &format!("SELECT {column} FROM {table}")),
            [kept],
            "{table}"
        );
    }
}
