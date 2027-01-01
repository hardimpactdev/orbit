//! `2026_12_28_990000_node_ids` on a database with the tables of every extension: each record that named a node holds its
//! identity, what cannot mean one node stops the upgrade, and the way back returns every row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use laravel::config::Env;
use orbit_hub_core::db::{hub_names, node_ids::upgrade, node_wire};
use orbit_hub_core::node_id::NodeId;
use rusqlite::{Connection, types::Value};

use crate::app;

const AT: &str = "2026-12-18 00:00:00+00:00";
pub(super) const KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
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

pub(super) fn open(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    db
}

pub(super) fn texts(db: &Connection, query: &str) -> Vec<String> {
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
        // These tests are about the identities alone. What builds on them has its own
        // (`what_builds_on_the_identities_survives_the_way_back`).
        let done = "INSERT INTO migrations (migration, batch) VALUES (?1, 0)";
        for migration in built_later() {
            db.execute(done, [migration]).unwrap();
        }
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

pub(super) fn hub(path: &Path) -> laravel::Application {
    app::configure(
        "127.0.0.1:8080",
        Env::from_iter([("APP_KEY", KEY)]),
        app::sqlite(path.to_str().unwrap()),
    )
    .create()
}

/// Starts the Hub's upgrade on `path`, as a deploy or a restart does.
pub(super) fn start(path: &Path) -> Result<(), String> {
    laravel::testing::__run(hub(path).scope(async || {
        let result = app::migrate().await.map_err(|err| format!("{err:?}"));
        laravel::db::default_connection().unwrap().close().await;
        result
    }))
}

/// Goes back to the release before, as a deploy that does not stay does.
pub(super) fn undo(path: &Path) {
    laravel::testing::__run(hub(path).scope(async || {
        let connection = laravel::db::default_connection().unwrap();
        connection
            .schema()
            .without_foreign_key_constraints(async |tx| {
                node_wire::undo(tx).await?;
                upgrade::undo(tx).await?;
                for migration in [node_wire::MIGRATION, upgrade::MIGRATION] {
                    tx.query("DELETE FROM migrations WHERE migration = ?1")
                        .bind(migration)
                        .statement()
                        .await?;
                }
                Ok(())
            })
            .await
            .unwrap();
        connection.close().await;
    }));
}

/// What builds on the identities, other than the transports of the orders: strict access and everything since.
fn built_later() -> impl Iterator<Item = &'static str> {
    let later = |migration: &&str| *migration > node_wire::MIGRATION;
    app::built_on_identities().into_iter().filter(later)
}

/// The next start of the [`former`] Hub also makes what builds on the identities.
fn with_access(db: &Connection) {
    for migration in built_later() {
        let forget = "DELETE FROM migrations WHERE migration = ?1";
        db.execute(forget, [migration]).unwrap();
    }
}

/// A deploy that does not stay undoes the identities with every later table in place. Their keys follow, back and forth.
#[test]
fn what_builds_on_the_identities_survives_the_way_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    former(&path);
    with_access(&open(&path));
    start(&path).unwrap();
    let db = open(&path);
    db.execute_batch(
        "INSERT INTO node_roles (node, role, status, created_at)
             SELECT id, 'proof', 'active', 't' FROM nodes WHERE name = 'n1';
         INSERT INTO node_roles_served (node, role) SELECT id, 'proof' FROM nodes WHERE name = 'n1';
         INSERT INTO firewall_held_paths (operation_id, node, consumer_node, service, zone, port, protocol, path)
             SELECT 'o', a.id, b.id, 's', 'wireguard', 1, 'tcp', 'host' FROM nodes a, nodes b
             WHERE a.name = 'n1' AND b.name = 'n2';
         INSERT INTO instance_unfinished_environments (id, operation_id, instance_id, written, created_at, side)
             SELECT 9001, 'u', MIN(id), 'sealed', 't', 'web' FROM instances;
         INSERT INTO firewall_held_paths (operation_id, node, consumer_node, service, zone, port, protocol, path, unfinished_id)
             SELECT 'u', a.id, b.id, 's', 'wireguard', 2, 'tcp', 'host', 9001 FROM nodes a, nodes b
             WHERE a.name = 'n1' AND b.name = 'n2';
         INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
             SELECT 7001, 'chat', '1', 'k', 's', 1, 't', 1;
         INSERT INTO websocket_app_targets (instance_id, websocket_app_id, created_at, updated_at)
             SELECT MIN(id), 7001, 't', 't' FROM instances;
         UPDATE websocket_app_targets SET listener_node = (SELECT id FROM nodes WHERE name = 'n1'),
             worker_listener_node = (SELECT id FROM nodes WHERE name = 'n2');
         INSERT INTO websocket_unresolved_listeners (instance_id, side)
             SELECT instance_id, 'web' FROM websocket_app_targets;
         INSERT INTO websocket_unattached_listeners (instance_id, side, listener_node)
             SELECT instance_id, 'worker', listener_node FROM websocket_app_targets;
         INSERT INTO wireguard_address_waits (address, node, revision, former_node)
             SELECT '10.44.0.9', a.id, 7, b.id FROM nodes a, nodes b WHERE a.name = 'n1' AND b.name = 'n2';
         INSERT INTO order_transports (order_id, node, transport, kind, receipt)
             SELECT 'left', id, 'bus', 'node.remove', '{\"ok\":true}' FROM nodes WHERE name = 'n1';",
    )
    .unwrap();
    let rows = |db: &Connection| {
        texts(
            db,
            "SELECT node || ' ' || consumer_node || ifnull(' ' || unfinished_id, '') FROM firewall_held_paths
             UNION ALL SELECT id || ' ' || written || ' ' || side FROM instance_unfinished_environments
             UNION ALL SELECT node || ' ' || role FROM node_roles_served WHERE role = 'proof'
             UNION ALL SELECT listener_node || ' ' || worker_listener_node FROM websocket_app_targets
             UNION ALL SELECT side FROM websocket_unresolved_listeners
             UNION ALL SELECT listener_node || ' ' || side FROM websocket_unattached_listeners
             UNION ALL SELECT node || ' ' || former_node || ' ' || address || ' ' || revision FROM wireguard_address_waits
             UNION ALL SELECT node || ' ' || order_id || ' ' || receipt FROM order_transports WHERE receipt IS NOT NULL",
        )
    };
    let sound = |db: &Connection| {
        assert!(texts(db, "SELECT \"table\" FROM pragma_foreign_key_check").is_empty());
    };
    let identified = rows(&db);
    drop(db);
    undo(&path);
    let db = open(&path);
    let named = [
        "n1 n2",
        "n1 n2 9001",
        "9001 sealed web",
        "n1 proof",
        "n1 n2",
        "web",
        "n1 worker",
        "n1 n2 10.44.0.9 7",
        "n1 left {\"ok\":true}",
    ];
    assert_eq!(rows(&db), named);
    sound(&db);
    drop(db);
    start(&path).unwrap();
    let db = open(&path);
    let ids = |names: &[String]| names.iter().map(|row| row.len()).collect::<Vec<_>>();
    assert_eq!(ids(&rows(&db)), ids(&identified));
    sound(&db);

    // The upgraded database still finds the paths of an unfinished environment by their index, and they go with it alone.
    let plan: String = db
        .query_row(
            "EXPLAIN QUERY PLAN SELECT id FROM firewall_held_paths WHERE unfinished_id = 9001",
            [],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("firewall_held_paths_unfinished"), "{plan}");
    db.execute_batch("PRAGMA foreign_keys = ON; DELETE FROM instance_unfinished_environments;")
        .unwrap();
    let left = "SELECT port || ifnull(unfinished_id, '') FROM firewall_held_paths";
    assert_eq!(texts(&db, left), ["1"]);
    sound(&db);
}

/// A role that is not `active` when the Hub begins to remember which ones ran: its Operations tell.
#[test]
fn a_failed_role_counts_as_served_only_when_an_operation_shows_that_it_ran() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    former(&path);
    let db = open(&path);
    with_access(&db);
    db.execute("DELETE FROM node_roles", []).unwrap();
    // Each role on `n1` with its status, whether it ran, and its Operations: kind, node, status and params.
    type Did = (&'static str, &'static str, &'static str, &'static str);
    let add = |status| ("node.role_add", "n1", status, "{}");
    let node: Did = ("node.add", "n1", "succeeded", r#"{"roles":["at-start"]}"#);
    let removal = r#"{"previous":"active"}"#;
    let roles: [(&str, &str, bool, Vec<Did>); 10] = [
        ("runs", "active", true, vec![]),
        // The node's own enrollment succeeded, and says nothing of a role that came later.
        ("later", "failed", false, vec![node, add("failed")]),
        ("at-start", "failed", true, vec![node, add("failed")]),
        (
            "stuck",
            "failed",
            true,
            vec![("node.role_remove", "n1", "failed", removal)],
        ),
        (
            "again",
            "failed",
            false,
            vec![
                add("succeeded"),
                ("node.role_remove", "n1", "succeeded", removal),
                add("failed"),
            ],
        ),
        (
            "moved-in",
            "failed",
            true,
            vec![("node.role_relocate", "n1", "succeeded", r#"{"from":"n2"}"#)],
        ),
        (
            "moved-out",
            "failed",
            false,
            vec![
                add("succeeded"),
                ("node.role_relocate", "n2", "succeeded", r#"{"from":"n1"}"#),
                add("failed"),
            ],
        ),
        ("leaving", "removing", true, vec![]),
        // Its removal says that it was `failed`, and nothing says that it ever ran.
        (
            "never-ran",
            "removing",
            false,
            vec![
                add("failed"),
                (
                    "node.role_remove",
                    "n1",
                    "running",
                    r#"{"previous":"failed"}"#,
                ),
            ],
        ),
        ("never", "failed", false, vec![]),
    ];
    let mut count = 0;
    for (role, status, _, operations) in &roles {
        let insert =
            "INSERT INTO node_roles (node, role, status, created_at) VALUES ('n1', ?1, ?2, ?3)";
        db.execute(insert, [role, status, AT]).unwrap();
        for (kind, on, status, params) in operations {
            count += 1;
            let mut params: serde_json::Value = serde_json::from_str(params).unwrap();
            if *kind != "node.add" {
                params["role"] = serde_json::json!(role);
            }
            db.execute(
                "INSERT INTO operations (id, node, kind, params, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                [
                    format!("op-{count}"),
                    (*on).to_owned(),
                    (*kind).to_owned(),
                    params.to_string(),
                    (*status).to_owned(),
                    format!("2026-12-19 00:00:{count:02}+00:00"),
                ],
            )
            .unwrap();
        }
    }
    drop(db);
    start(&path).unwrap();
    let served = texts(
        &open(&path),
        "SELECT role FROM node_roles_served ORDER BY role",
    );
    let mut expected: Vec<&str> = roles.iter().filter(|r| r.2).map(|r| r.0).collect();
    expected.sort_unstable();
    assert_eq!(served, expected);
}

/// A converge names each node's outcome in `nodes`, as `operations::converge::finish` stores it: for one node as for many, and
/// also when another node failed. A role is in `roles` when its node converged it, and in `unchanged` when it was in order.
#[test]
fn a_converge_shows_that_a_role_ran_on_its_own_node_alone() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    former(&path);
    let db = open(&path);
    with_access(&db);
    db.execute("DELETE FROM node_roles", []).unwrap();
    let converged = |roles: serde_json::Value, unchanged: serde_json::Value| {
        json!({"status": "converged", "unchanged": unchanged, "observed_at": null, "roles": roles,
            "duration_ms": 5})
    };
    let role = |role: &str, status: &str| json!({role: {"status": status, "steps": []}});
    let one = json!({"nodes": {"n1": converged(role("single", "converged"), json!(["role:in-order"]))}, "duration_ms": 6});
    let many = json!({"nodes": {
        "n1": converged(role("batch", "unchanged"), json!(["role:batch-order", "tool:apt/jq"])),
        "n2": converged(role("elsewhere", "converged"), json!(["role:elsewhere-order"])),
    }, "duration_ms": 6});
    // The batch failed for the other node.
    let partly = json!({"nodes": {
        "n1": converged(role("partly", "converged"), json!([])),
        "n2": {"status": "failed", "error_code": "action.failed"},
    }, "duration_ms": 6});
    let lost = json!({"nodes": {"n1": {"status": "failed", "error_code": "action.failed"}}, "duration_ms": 6});
    // An earlier node had the name `again`.
    let earlier = json!({"nodes": {"again": converged(role("former", "converged"), json!([]))}, "duration_ms": 6});
    let removed = json!({"role": "removed", "previous": "active"});
    let batch = json!({"nodes": ["n1", "n2"], "full": true});
    let single = json!({"roles": null, "full": false});
    for (count, (kind, node, params, status, result, at)) in [
        (
            "node.converge",
            "n1",
            &single,
            "succeeded",
            &one,
            "2026-12-19 00:00:01+00:00",
        ),
        (
            "node.converge",
            "*",
            &batch,
            "succeeded",
            &many,
            "2026-12-19 00:00:02+00:00",
        ),
        (
            "node.converge",
            "*",
            &batch,
            "failed",
            &partly,
            "2026-12-19 00:00:03+00:00",
        ),
        (
            "node.converge",
            "n1",
            &single,
            "failed",
            &lost,
            "2026-12-19 00:00:04+00:00",
        ),
        (
            "node.converge",
            "again",
            &single,
            "succeeded",
            &earlier,
            BEFORE,
        ),
        (
            "node.converge",
            "n1",
            &single,
            "succeeded",
            &json!({"nodes": {"n1": converged(role("removed", "converged"), json!([]))}}),
            "2026-12-19 00:00:05+00:00",
        ),
        (
            "node.role_remove",
            "n1",
            &removed,
            "succeeded",
            &json!({}),
            "2026-12-19 00:00:06+00:00",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let row = "INSERT INTO operations (id, node, kind, params, status, created_at, result) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
        let values = [
            &format!("op-{count}"),
            node,
            kind,
            &params.to_string(),
            status,
            at,
            &result.to_string(),
        ];
        db.execute(row, values).unwrap();
    }
    let ran = ["batch", "batch-order", "in-order", "partly", "single"];
    let never = [
        "elsewhere",
        "elsewhere-order",
        "former",
        "removed",
        "unheard",
    ];
    for role in ran.iter().chain(&never) {
        let row =
            "INSERT INTO node_roles (node, role, status, created_at) VALUES (?1, ?2, 'failed', ?3)";
        let node = if *role == "former" { "again" } else { "n1" };
        db.execute(row, [node, role, AT]).unwrap();
    }
    db.execute(
        "UPDATE node_roles SET status = 'removing' WHERE role IN ('single', 'in-order')",
        [],
    )
    .unwrap();
    drop(db);
    start(&path).unwrap();
    let served = "SELECT role FROM node_roles_served ORDER BY role";
    assert_eq!(texts(&open(&path), served), ran);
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
    // The upgrade adds the transports of the orders, which are keyed by the identity from the start.
    let mut with_orders = keyed.clone();
    with_orders.insert(
        ["order_transports", "node", "CASCADE"]
            .map(str::to_owned)
            .into(),
    );
    assert_eq!(
        keys(&db, "id"),
        with_orders,
        "each key keeps what a delete does"
    );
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

    db.execute(
        "INSERT INTO order_transports (order_id, node, transport) VALUES ('order', ?1, 'bus')",
        [&n1],
    )
    .unwrap();
    // The stages the nodes keep have their names of now.
    let labels = "SELECT l.label || ' ' || n.name FROM replica_node_labels l JOIN nodes n ON n.id = l.node ORDER BY 1";
    let named = ["again again", "n1 n1", "n2 n2"];
    assert_eq!(texts(&db, labels), named);
    let upgraded = contents(&db);
    start(&path).unwrap();
    assert_eq!(contents(&db), upgraded, "a restart changes nothing");
    drop(db);

    undo(&path);
    // The release before ignores the transports of the orders. They stay, for the next upgrade.
    assert_eq!(keys(&open(&path), "name"), with_orders);
    let order = "SELECT order_id || ' ' || node || ' ' || transport FROM order_transports";
    assert_eq!(texts(&open(&path), order), ["order n1 bus"]);
    let copy = dir.path().join("returned.db");
    std::fs::copy(&path, &copy).unwrap();
    let returned = open(&copy);
    returned
        .execute_batch(
            "DROP TABLE order_transports;
             ALTER TABLE operations DROP COLUMN orders_pinned;
             DELETE FROM migrations WHERE migration = '2026_12_28_990000_order_transports';",
        )
        .unwrap();
    let returned = contents(&returned);
    for (table, rows) in &before {
        assert_eq!(&returned[table], rows, "{table}");
    }
    assert_eq!(returned.len(), before.len());
    start(&path).unwrap();
    let db = open(&path);
    let n1 = texts(&db, "SELECT id FROM nodes WHERE name = 'n1'").remove(0);
    assert_eq!(texts(&db, order), [format!("order {n1} bus")]);
    assert_eq!(texts(&db, labels), named, "of the new identities");
}

/// What still decides something and can mean no single node of today stops the upgrade before it changes anything.
#[test]
fn a_reference_that_means_no_single_node_stops_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    for (number, (statement, reason)) in [
        ("UPDATE vpn SET hub_node = 'ghost'", "vpn.hub_node names node \"ghost\""),
        ("UPDATE private_dns_records SET requester = 'unknown'", "private_dns_records.requester"),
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
        (
            "UPDATE projects SET created_at = '2026-12-17 00:00:00+00:00';
             UPDATE task_project_runners SET node = 'again'",
            "task_project_runners.node",
        ),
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

/// Another node had the name `mac` until the end of the 19th, and `mac` is older than that: it was renamed to a name that
/// a removed node, or one renamed since, left. Each of these alone shows it.
const VACATED: [&str; 3] = [
    // Accepted on the 18th, and over only on the 20th.
    "INSERT INTO operations (id, node, kind, params, status, created_at, finished_at) VALUES
        ('removed', 'mac', 'node.remove', '{}', 'succeeded', '2026-12-18 01:00:00+00:00', '2026-12-20 00:00:00+00:00');",
    "INSERT INTO activities (request_id, command, method, path, status, target_type, target_id, properties, created_at) VALUES
        ('to', 'node:update', 'PATCH', '/', 'succeeded', 'node', 'spare', '{\"input\":{\"name\":\"Mac\"}}', '2026-12-20 00:00:00+00:00');",
    "INSERT INTO activities (request_id, command, method, path, status, target_type, target_id, properties, created_at) VALUES
        ('from', 'node:update', 'PATCH', '/', 'succeeded', 'node', 'mac', '{\"input\":{\"name\":\"moved\"}}', '2026-12-20 00:00:00+00:00');",
];

/// [`former`] with `mac`, which is as old as the other nodes.
fn with_mac(path: &Path, more: &str) -> Connection {
    former(path);
    let db = open(path);
    db.execute_batch(&format!(
        "DELETE FROM node_removals;
         INSERT INTO nodes (name, host, created_at) VALUES ('mac', 'h', '{AT}');
         {more}"
    ))
    .unwrap();
    db
}

/// Starts the upgrade, which `record` stops, and checks that nothing changed.
fn assert_stopped(path: &Path, db: &Connection, record: &str) {
    let before = contents(db);
    let refused = start(path).unwrap_err();
    assert!(
        refused.contains(&format!("{record} names node \"mac\"")),
        "{record}: {refused}"
    );
    assert_eq!(contents(db), before, "{record}");
}

/// A node may be older than what another one left under the name it was renamed to. None of it becomes its own: no Mac
/// hint, no Metrics placement, no open work.
#[test]
fn a_node_renamed_to_a_vacated_name_gets_nothing_of_who_left_it() {
    let dir = tempfile::tempdir().unwrap();
    let left = [
        (
            "UPDATE tasks SET runner_node = 'mac', created_at = '2026-12-19 00:00:00+00:00',
                 updated_at = '2026-12-21 00:00:00+00:00'",
            "tasks.runner_node",
        ),
        // The moment the name was given up is not after it.
        (
            "UPDATE tasks SET runner_node = 'mac', created_at = '2026-12-20 00:00:00+00:00'",
            "tasks.runner_node",
        ),
        (
            "UPDATE task_instances SET host = 'mac', slot_taken_at = '2026-12-19 00:00:00+00:00'",
            "task_instances.host",
        ),
        (
            "UPDATE task_project_runners SET node = 'mac'",
            "task_project_runners.node",
        ),
        (
            "UPDATE metrics_stack SET node = 'mac'",
            "metrics_stack.node",
        ),
        (
            "UPDATE analytics_stack SET node = 'mac'",
            "analytics_stack.node",
        ),
        (
            "UPDATE operations SET node = 'mac' WHERE id = 'copy'",
            "operations.node",
        ),
        (
            "UPDATE operations SET params = '{\"nodes\":[\"mac\"]}' WHERE id = 'many'",
            "open Operation many",
        ),
    ];
    for (evidence, vacated) in VACATED.into_iter().enumerate() {
        for (number, (statement, record)) in left.into_iter().enumerate() {
            let path = dir.path().join(format!("{evidence}-{number}.db"));
            let db = with_mac(&path, &format!("{vacated} {statement};"));
            assert_stopped(&path, &db, record);
        }
    }
}

/// A sign-in that the node which left the name had started is not finished by the one that took it. One that began
/// after that is its own.
#[test]
fn a_pending_sign_in_is_of_the_node_that_had_the_name_when_it_began() {
    let dir = tempfile::tempdir().unwrap();
    for (evidence, vacated) in VACATED.into_iter().enumerate() {
        // The sign-in is still open, so it all happens later.
        let vacated = vacated.replace("2026-12-20 00:00:00", "2999-01-01 00:00:00");
        for (number, (expires, own)) in
            [("00:09:59", false), ("00:10:00", false), ("00:10:01", true)]
                .into_iter()
                .enumerate()
        {
            let path = dir.path().join(format!("{evidence}-{number}.db"));
            let db = with_mac(
                &path,
                &format!(
                    "{vacated} UPDATE github_oauth_states SET caller_node = 'mac',
                         expires_at = '2999-01-01 {expires}+00:00';"
                ),
            );
            if own {
                start(&path).unwrap();
                assert_eq!(
                    texts(&db, "SELECT caller_node FROM github_oauth_states"),
                    texts(&db, "SELECT id FROM nodes WHERE name = 'mac'")
                );
            } else {
                assert_stopped(&path, &db, "github_oauth_states.caller_node");
            }
        }
    }
}

/// What was made after the name was given up is of the node that has it, and an update that gave up no name says nothing.
#[test]
fn a_node_keeps_what_is_its_own_under_a_vacated_name() {
    let dir = tempfile::tempdir().unwrap();
    let hint = "UPDATE tasks SET runner_node = 'mac'";
    for (number, more) in VACATED
        .map(|vacated| format!("{vacated} {hint}, created_at = '2026-12-20 00:00:01+00:00';"))
        .into_iter()
        .chain([format!(
            "INSERT INTO operations (id, node, kind, params, status, created_at) VALUES
                ('kept', 'mac', 'node.remove', '{{}}', 'failed', '2026-12-20 00:00:00+00:00');
             INSERT INTO activities (request_id, command, method, path, status, target_type, target_id, properties, created_at)
             VALUES
                ('refused', 'node:update', 'PATCH', '/', 'failed', 'node', 'mac', '{{\"input\":{{\"name\":\"moved\"}}}}', '2026-12-20 00:00:00+00:00'),
                ('spelled', 'node:update', 'PATCH', '/', 'succeeded', 'node', 'mac', '{{\"input\":{{\"name\":\"MAC\"}}}}', '2026-12-20 00:00:00+00:00'),
                ('platform', 'node:update', 'PATCH', '/', 'succeeded', 'node', 'mac', '{{\"input\":{{\"platform\":\"macos\"}}}}', '2026-12-20 00:00:00+00:00'),
                ('unread', 'node:update', 'PATCH', '/', 'succeeded', 'node', 'mac', 'no JSON', '2026-12-20 00:00:00+00:00');
             {hint};"
        )])
        .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        let db = with_mac(&path, &more);
        start(&path).unwrap();
        assert_eq!(
            texts(&db, "SELECT runner_node FROM tasks"),
            texts(&db, "SELECT id FROM nodes WHERE name = 'mac'"),
            "{more}"
        );
    }
}

/// Runs `work` in the application over `path`, and closes its database.
fn within<T>(path: &Path, work: impl AsyncFnOnce() -> T) -> T {
    laravel::testing::__run(hub(path).scope(async || {
        let done = work().await;
        laravel::db::default_connection().unwrap().close().await;
        done
    }))
}

/// Saves a Project schedule whose tasks ask for the Mac `node`, as the release before the identities did.
fn save_schedule(path: &Path, node: &str, created: &str) {
    within(path, async || {
        let spec = serde_json::json!({"calendar": "hourly", "title": "t", "brief": "b", "objectives": [],
            "runner": {"node": node, "vm_template": "base"}, "mode": "autopilot"});
        orbit_hub_core::db::sql(
            "INSERT INTO project_schedules (id, project_id, name, environments, spec, target_kind, created_at, updated_at)
             VALUES ('schedule', (SELECT id FROM projects), 'nightly', '[]', ?1, 'task', ?2, ?2)",
        )
        .unwrap()
        .bind(orbit_hub_core::db::encrypt(spec).await.unwrap())
        .bind(created)
        .statement()
        .await
        .unwrap();
    });
}

/// The Mac that the stored spec names.
fn stored_mac(path: &Path) -> String {
    within(path, async || {
        let row =
            orbit_hub_core::db::sql("SELECT spec FROM project_schedules WHERE id = 'schedule'")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .unwrap();
        let spec = orbit_hub_core::db::secret_map(&row, 0).unwrap();
        spec["runner"]["node"].as_str().unwrap().to_owned()
    })
}

/// The Mac in the encrypted spec of a Project schedule moves when it can mean one node, follows that node, and goes back.
#[test]
fn the_mac_of_a_project_schedule_moves_with_its_encrypted_spec() {
    use orbit_hub_core::db::schedules::{ProjectScheduleSpec, project_schedule_by_id};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("moves.db");
    former(&path);
    save_schedule(&path, "n1", AT);
    start(&path).unwrap();
    let db = open(&path);
    let n1 = texts(&db, "SELECT id FROM nodes WHERE name = 'n1'");
    assert_eq!([stored_mac(&path)], *n1);
    // It is renamed, and another node takes the name.
    db.execute_batch(
        "UPDATE nodes SET name = 'renamed' WHERE name = 'n1';
         INSERT INTO nodes (id, name, host, created_at)
            VALUES ('0190a000-0000-4000-8000-000000000001', 'n1', 'h', '2026-12-20 00:00:00+00:00');",
    )
    .unwrap();
    let shown = within(&path, async || {
        let schedule = project_schedule_by_id("schedule").await.unwrap().unwrap();
        match schedule.spec {
            ProjectScheduleSpec::Task { task, .. } => task.runner.unwrap()["node"].clone(),
            other => panic!("{other:?}"),
        }
    });
    assert_eq!(shown, "renamed");
    assert_eq!([stored_mac(&path)], *n1);
    undo(&path);
    assert_eq!(stored_mac(&path), "renamed");
}

/// Enabling or disabling a schedule chooses no Mac. The one it was saved for was renamed, which never reached the spec, and
/// another one has the name: a younger one, or an older one that was renamed to it. Nor does a name nobody has mean one.
#[test]
fn a_toggled_project_schedule_does_not_choose_who_took_the_name_of_its_mac() {
    let dir = tempfile::tempdir().unwrap();
    let younger = "UPDATE nodes SET created_at = '2026-12-20 01:00:00+00:00' WHERE name = 'mac';";
    for (number, (more, node, created)) in [
        (younger.to_owned(), "mac", AT),
        (format!("{} {younger}", VACATED[2]), "mac", AT),
        (VACATED[0].to_owned(), "mac", AT),
        (VACATED[1].to_owned(), "mac", AT),
        (VACATED[2].to_owned(), "mac", AT),
        (String::new(), "mac", BEFORE),
        (String::new(), "ghost", AT),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("{number}.db"));
        let db = with_mac(&path, &more);
        save_schedule(&path, node, created);
        for enabled in [false, true] {
            within(&path, async || {
                orbit_hub_core::db::schedules::set_project_schedule_enabled(
                    "schedule",
                    enabled,
                    None,
                    chrono::Utc::now(),
                )
                .await
                .unwrap();
            });
        }
        let toggled = "SELECT id FROM project_schedules WHERE julianday(updated_at) > julianday('2026-12-20 01:00:00')";
        assert_eq!(texts(&db, toggled), ["schedule"]);
        let before = contents(&db);
        let refused = start(&path).unwrap_err();
        assert!(
            refused.contains(&format!(
                "the runner of Project schedule schedule names node \"{node}\""
            )),
            "{more}: {refused}"
        );
        assert_eq!(contents(&db), before, "{more}");
        assert_eq!(stored_mac(&path), node);
    }
    // One that was saved after the name was given up means who has it.
    for (number, vacated) in VACATED.into_iter().enumerate() {
        let path = dir.path().join(format!("own-{number}.db"));
        let db = with_mac(&path, vacated);
        save_schedule(&path, "mac", "2026-12-20 00:00:01+00:00");
        start(&path).unwrap();
        assert_eq!(
            [stored_mac(&path)],
            *texts(&db, "SELECT id FROM nodes WHERE name = 'mac'")
        );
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

/// A project created after a name was vacated (or renamed to) owns its runner hint; an imported DNS
/// override written by `vpn:import` after a node took its name belongs to that node, while one
/// imported before or at the vacate stops the upgrade.
#[test]
fn project_runner_and_imported_dns_follow_the_node_that_held_the_name_then() {
    let dir = tempfile::tempdir().unwrap();
    for (evidence, vacated) in VACATED.into_iter().enumerate() {
        // Project created after `mac` was vacated at 2026-12-20 00:00:00: runner follows `mac`.
        let path = dir.path().join(format!("runner-after-{evidence}.db"));
        let db = with_mac(
            &path,
            &format!(
                "{vacated}
                 UPDATE projects SET created_at = '2026-12-20 00:00:01+00:00';
                 UPDATE task_project_runners SET node = 'mac';"
            ),
        );
        start(&path).unwrap();
        assert_eq!(
            texts(&db, "SELECT node FROM task_project_runners"),
            texts(&db, "SELECT id FROM nodes WHERE name = 'mac'")
        );

        // Project created at the exact vacate moment: still refused.
        let path = dir.path().join(format!("runner-at-{evidence}.db"));
        let db = with_mac(
            &path,
            &format!(
                "{vacated}
                 UPDATE projects SET created_at = '2026-12-20 00:00:00+00:00';
                 UPDATE task_project_runners SET node = 'mac';"
            ),
        );
        assert_stopped(&path, &db, "task_project_runners.node");

        // `vpn:import` ran after `mac` was vacated: imported override follows `mac`.
        let path = dir.path().join(format!("dns-after-{evidence}.db"));
        let db = with_mac(
            &path,
            &format!(
                "{vacated}
                 INSERT INTO activities (request_id, command, method, path, status, created_at)
                    VALUES ('imp', 'vpn:import', 'POST', '/api/v1/vpn/import', 'succeeded', '2026-12-20 00:00:01+00:00');
                 UPDATE private_dns_records SET requester = 'mac';"
            ),
        );
        start(&path).unwrap();
        assert_eq!(
            texts(&db, "SELECT requester FROM private_dns_records"),
            texts(&db, "SELECT id FROM nodes WHERE name = 'mac'")
        );

        // `vpn:import` ran at or before `mac` was vacated: still refused.
        let path = dir.path().join(format!("dns-before-{evidence}.db"));
        let db = with_mac(
            &path,
            &format!(
                "{vacated}
                 INSERT INTO activities (request_id, command, method, path, status, created_at)
                    VALUES ('imp', 'vpn:import', 'POST', '/api/v1/vpn/import', 'succeeded', '2026-12-20 00:00:00+00:00');
                 UPDATE private_dns_records SET requester = 'mac';"
            ),
        );
        assert_stopped(&path, &db, "private_dns_records.requester");
    }

    // A replacement node created after `vpn:import` still stops the upgrade (neither deleted nor adopted).
    let path = dir.path().join("dns-replaced-after-import.db");
    former(&path);
    let db = open(&path);
    db.execute_batch(
        "DELETE FROM node_removals;
         INSERT INTO nodes (name, host, created_at) VALUES ('ghost', 'h', '2026-12-20 00:00:00+00:00');
         INSERT INTO activities (request_id, command, method, path, status, created_at)
            VALUES ('imp', 'vpn:import', 'POST', '/api/v1/vpn/import', 'succeeded', '2026-12-19 00:00:00+00:00');
         UPDATE private_dns_records SET requester = 'ghost';",
    )
    .unwrap();
    let before = contents(&db);
    let refused = start(&path).unwrap_err();
    assert!(
        refused.contains("private_dns_records.requester names node \"ghost\""),
        "{refused}"
    );
    assert_eq!(contents(&db), before);
}

/// Pre-`node_ids` node removal left removed nodes' imported private DNS overrides behind; the
/// upgrade deletes those orphaned rows while keeping global, peer, and live node overrides.
#[test]
fn orphaned_private_dns_records_of_removed_nodes_are_deleted_on_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orphaned-dns.db");
    former(&path);
    let db = open(&path);
    db.execute_batch(
        "INSERT INTO vpn_peers VALUES ('peer', '10.44.0.20', 'k', 't');
         INSERT INTO private_dns_records (kind, name, address, requester) VALUES
            ('record', 'global.orbit', '10.44.0.3', ''),
            ('record', 'reverb.orbit', '10.44.0.3', 'ghost'),
            ('record', 'reverb.orbit', '10.44.0.3', 'peer');",
    )
    .unwrap();
    start(&path).unwrap();
    let n1 = texts(&db, "SELECT id FROM nodes WHERE name = 'n1'");
    let mut requesters = texts(
        &db,
        "SELECT requester FROM private_dns_records ORDER BY requester",
    );
    let mut expected = vec![String::new(), n1[0].clone(), "peer".to_owned()];
    expected.sort();
    requesters.sort();
    assert_eq!(requesters, expected);
}

/// Pre-squash schemas aligned columns in `CREATE TABLE nodes` with extra whitespace (e.g.
/// `name       TEXT PRIMARY KEY,`). Upgrading to IDs, undoing back to names, and re-upgrading
/// must handle that DDL cleanly without dropping the `id` column.
#[test]
fn nodes_table_with_aligned_whitespace_ddl_upgrades_and_undoes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aligned-ddl.db");
    former(&path);
    let db = open(&path);
    let original_ddl: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'nodes'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let aligned_ddl =
        original_ddl.replacen("name TEXT PRIMARY KEY,", "name       TEXT PRIMARY KEY,", 1);
    assert_ne!(aligned_ddl, original_ddl);
    let aligned_tmp = aligned_ddl.replacen("CREATE TABLE nodes", "CREATE TABLE nodes_aligned", 1);
    db.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;
         {aligned_tmp};
         INSERT INTO nodes_aligned SELECT * FROM nodes;
         DROP TABLE nodes;
         ALTER TABLE nodes_aligned RENAME TO nodes;
         PRAGMA foreign_keys = ON;"
    ))
    .unwrap();
    drop(db);

    start(&path).unwrap();
    let db = open(&path);
    assert!(texts(&db, r#"SELECT "table" FROM pragma_foreign_key_check"#).is_empty());
    let upgraded_cols = texts(
        &db,
        "SELECT name FROM pragma_table_info('nodes') ORDER BY cid",
    );
    assert_eq!(upgraded_cols[0], "id");
    assert_eq!(upgraded_cols[1], "name");
    assert_eq!(
        texts(&db, "SELECT name FROM nodes ORDER BY name"),
        vec!["again", "n1", "n2"]
    );
    drop(db);

    undo(&path);
    let db = open(&path);
    assert!(texts(&db, r#"SELECT "table" FROM pragma_foreign_key_check"#).is_empty());
    let undone_cols = texts(
        &db,
        "SELECT name FROM pragma_table_info('nodes') ORDER BY cid",
    );
    assert_eq!(undone_cols[0], "name");
    assert!(!undone_cols.contains(&"id".to_owned()));
    drop(db);

    start(&path).unwrap();
    let db = open(&path);
    assert!(texts(&db, r#"SELECT "table" FROM pragma_foreign_key_check"#).is_empty());
    assert_eq!(
        texts(&db, "SELECT name FROM nodes ORDER BY name"),
        vec!["again", "n1", "n2"]
    );
}
