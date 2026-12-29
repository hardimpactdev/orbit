use std::collections::BTreeMap;

use orbit_proto::object;

use super::*;

/// The name the Hub had.
const FORMER: &str = "gateway";
const ADDRESS: &str = "10.44.0.1";
const UNIT: &str = "orbit-hub.service";
const AGENT_KEY: &str = "UAGENT";

/// A host whose units, broker and Agent are only what the test says; it notes each call and fails the one named.
#[derive(Default)]
struct Fake {
    hub_env: PathBuf,
    database: PathBuf,
    /// Another host runs the broker.
    external: bool,
    /// The phase whose users the broker's config names, and the one the running broker read.
    config: Phase,
    running: Phase,
    hub_down: bool,
    agent_env: PathBuf,
    /// The name the running Agent connected with.
    agent_as: String,
    /// The orders the Agent took and has not finished.
    taken: u64,
    /// Orders it takes just before the Hub stops.
    taken_late: u64,
    /// The Hub sends an order over the message bus just before it stops.
    late_on_bus: bool,
    /// Whether the Hub admitted an Operation on the node while the Agent was awaited.
    admitted: Vec<bool>,
    fail: Option<&'static str>,
    /// A real broker, which is cleaned up as the command does it.
    broker: Option<System>,
    legacy: Vec<String>,
    orders: u64,
    calls: Vec<String>,
}

impl Fake {
    fn call(&mut self, name: &str, detail: &str) -> Result<()> {
        self.calls
            .push(format!("{name} {detail}").trim().to_owned());
        if self.fail == Some(name) {
            self.fail = None;
            bail!("{name} failed");
        }
        Ok(())
    }
}

impl Host for Fake {
    async fn hub_unit(&mut self) -> Result<String> {
        Ok(UNIT.into())
    }
    async fn hub_env(&mut self, _: &str) -> Result<PathBuf> {
        Ok(self.hub_env.clone())
    }
    async fn hub_runs(&mut self, _: &str) -> Result<bool> {
        Ok(!self.hub_down)
    }
    async fn stop_hub(&mut self, _: &str) -> Result<()> {
        self.call("stop", "")?;
        self.hub_down = true;
        self.taken += std::mem::take(&mut self.taken_late);
        if std::mem::take(&mut self.late_on_bus) {
            rusqlite::Connection::open(&self.database)?.execute_batch(ON_BUS)?;
        }
        Ok(())
    }
    async fn start_hub(&mut self, _: &str) -> Result<()> {
        let node = env_value(&self.hub_env, SERVING_NODE)?.unwrap();
        self.call("serve", &node)?;
        self.hub_down = false;
        Ok(())
    }
    async fn restart_agent(&mut self, _: &str) -> Result<()> {
        self.call("agent", "")?;
        self.agent_as = env_value(&self.agent_env, AGENT_NODE)?.unwrap();
        Ok(())
    }
    async fn agent_connected(&mut self, tokens: &[String], nats_key: &str) -> Result<bool> {
        assert_eq!(nats_key, AGENT_KEY);
        Ok(tokens.contains(&self.agent_as))
    }
    async fn converge_broker(&mut self, restart: bool) -> Result<bool> {
        self.call("broker", if restart { "restart" } else { "" })?;
        if self.external {
            return Ok(false);
        }
        let stored = nats_user::read_stored(&self.database)?;
        let changed = std::mem::replace(&mut self.config, stored) != stored;
        if changed || restart {
            self.running = self.config;
        }
        Ok(true)
    }
    async fn admits(&mut self, phase: Phase) -> Result<bool> {
        Ok(if phase.connects_as_hub() {
            self.running.admits_hub()
        } else {
            self.running.admits_legacy()
        })
    }
    async fn unfinished_orders(&mut self, _: &str) -> Result<(u64, u64)> {
        Ok((self.orders, self.taken))
    }
    async fn drop_orders(&mut self, node: &str) -> Result<()> {
        self.call("drop", node)
    }
    async fn add_node(&mut self, node: &str) -> Result<()> {
        self.call("consumer", node)
    }
    async fn forget_node(&mut self, node: &str) -> Result<()> {
        self.call("forget", node)?;
        let Some(broker) = &mut self.broker else {
            return Ok(());
        };
        broker.forget_node(node).await?;
        for bucket in [
            object::in_bucket("alt", node),
            object::out_bucket("alt", node),
        ] {
            assert!(!broker.has_bucket(&bucket).await, "{bucket}");
        }
        // The name is free only after that.
        let reserved: String = rusqlite::Connection::open(&self.database)?.query_row(
            "SELECT reserved_name FROM hub_rename",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(reserved, node);
        Ok(())
    }
    async fn await_agent(&mut self, tokens: &[String], nats_key: &str) -> Result<()> {
        assert_eq!(nats_key, AGENT_KEY);
        let node = &tokens[0];
        self.admitted.push(
            rusqlite::Connection::open(&self.database)?
                .execute(
                    "INSERT INTO operations (id, node, kind, params, status, created_at)
                     VALUES ('probe', '*', 'node.converge', json_object('nodes', json_array(?1)), 'queued', 't')",
                    [node],
                )
                .is_ok(),
        );
        rusqlite::Connection::open(&self.database)?
            .execute("DELETE FROM operations WHERE id = 'probe'", [])?;
        self.call("connected", node)
    }
    async fn legacy_connections(&mut self) -> Result<Vec<String>> {
        Ok(self.legacy.clone())
    }
}

/// A migrated Hub database, made once: its serving node `gateway` runs an Agent, holds the Hub's role and a record in
/// every kind of column that names a node; node `edge` is the WireGuard hub.
fn template() -> &'static [u8] {
    static TEMPLATE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orbit.db");
        laravel::testing::__run(
            crate::app::tool(
                path.to_str().unwrap(),
                orbit_hub_core::access::WireGuardNetwork::testing(),
            )
            .scope(async || {
                crate::app::migrate().await.unwrap();
                laravel::db::default_connection().unwrap().close().await;
            }),
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = ON;
             INSERT INTO nodes (id, name, legacy_wire_name, host, platform, agent, wireguard_ip, nats_key, seal_key, created_at) VALUES
               ('00000000-0000-4000-8000-000000000001', 'gateway', 'gateway', 'h', 'linux', 1, '{ADDRESS}', '{AGENT_KEY}', 'seal', '2026-12-18 00:00:00+00:00'),
               ('00000000-0000-4000-8000-000000000002', 'edge', 'edge', 'e', 'linux', 1, '10.44.0.2', 'UEDGE', 'seal-2', '2026-12-18 00:00:00+00:00');
             INSERT INTO node_roles (node, role, status, created_at) VALUES
               ((SELECT id FROM nodes WHERE name = 'gateway'), 'gateway', 'active', '2026-12-18 00:00:00+00:00'), ((SELECT id FROM nodes WHERE name = 'edge'), 'vpn', 'active', '2026-12-18 00:00:00+00:00');
             INSERT INTO node_access (consumer, serving, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'edge'), (SELECT id FROM nodes WHERE name = 'gateway'), '2026-12-18 00:00:00+00:00');
             INSERT INTO vpn (id, address, listen_port, domain, hub_node, updated_at)
               VALUES (1, '10.44.0.2/24', 51820, 'orbit', (SELECT id FROM nodes WHERE name = 'edge'), '2026-12-18 00:00:00+00:00');
             INSERT INTO conn_node_environments
                 (node, environment_id, label, url, admin_session, created_at, updated_at)
               VALUES ((SELECT id FROM nodes WHERE name = 'gateway'), 'env', 'l', 'u', 's', '2026-12-18 00:00:00+00:00', '2026-12-18 00:00:00+00:00');
             INSERT INTO conn_node_held_sessions (node, consumer, label, status, created_at, updated_at)
               VALUES ((SELECT id FROM nodes WHERE name = 'gateway'), (SELECT id FROM nodes WHERE name = 'edge'), 'held', 'issuing', '2026-12-18 00:00:00+00:00', '2026-12-18 00:00:00+00:00');
             INSERT INTO metrics_stack (id, node, domain, deployment) VALUES (1, (SELECT id FROM nodes WHERE name = 'gateway'), 'm.orbit', 'd');
             INSERT INTO operations (id, node, kind, params, status, created_at)
               VALUES ('past', (SELECT id FROM nodes WHERE name = 'gateway'), 'node.converge', '{{}}', 'succeeded', '2026-12-18 00:00:00+00:00');
             INSERT INTO operations (id, node, kind, params, status, created_at)
               VALUES ('former', 'hub', 'node.remove', '{{}}', 'succeeded', '2026-12-18 00:00:00+00:00');
             INSERT INTO private_dns_records (kind, name, address, requester)
               VALUES ('record', 'app.test', '10.44.0.7', (SELECT id FROM nodes WHERE name = 'gateway'));
             INSERT INTO activities (request_id, command, method, path, status, target_node, created_at)
               VALUES ('r', 'c', 'GET', '/', 'ok', 'gateway', '2026-12-18 00:00:00+00:00');
             PRAGMA journal_mode = DELETE;"
        ))
        .unwrap();
        drop(conn);
        fs::read(&path).unwrap()
    });
    &TEMPLATE
}

struct Fixture {
    _dir: tempfile::TempDir,
    rename: Rename<Fake>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.db");
        fs::write(&database, template()).unwrap();
        let hub_env = dir.path().join("hub.env");
        fs::write(
            &hub_env,
            format!("# ORBIT_SERVING_NODE=old\nAPP_KEY=synthetic=\nORBIT_SERVING_NODE=\"gateway\"\nORBIT_SERVING_ADDRESS={ADDRESS}"),
        )
        .unwrap();
        let agent_env = dir.path().join("agent.env");
        fs::write(
            &agent_env,
            "ORBIT_NATS_URL=nats://x:4222\nORBIT_NODE=gateway\n",
        )
        .unwrap();
        let rename = Rename {
            database: database.clone(),
            address: ADDRESS.into(),
            agent_env: agent_env.clone(),
            agent_unit: "orbit-agent.service".into(),
            host: Fake {
                hub_env,
                database,
                agent_env,
                agent_as: "gateway".into(),
                ..Fake::default()
            },
        };
        drop(rename.lock().unwrap());
        Self { _dir: dir, rename }
    }

    fn prepared() -> Self {
        let mut f = Self::new();
        run(f.rename.prepare()).unwrap();
        f.rename.host.calls.clear();
        f
    }

    fn exec(&self, statement: &str) {
        rusqlite::Connection::open(&self.rename.database)
            .unwrap()
            .execute_batch(statement)
            .unwrap();
    }

    fn one(&self, query: &str) -> String {
        rusqlite::Connection::open(&self.rename.database)
            .unwrap()
            .query_row(query, [], |row| row.get(0))
            .unwrap()
    }

    fn phase(&self) -> Phase {
        nats_user::read_stored(&self.rename.database).unwrap()
    }

    fn names(&self) -> (String, String) {
        let hub = env_value(&self.rename.host.hub_env, SERVING_NODE).unwrap();
        let agent = env_value(&self.rename.agent_env, AGENT_NODE).unwrap();
        (hub.unwrap(), agent.unwrap())
    }

    /// Every row of every table but the rotation's own, as text.
    fn records(&self) -> BTreeMap<String, Vec<String>> {
        let conn = rusqlite::Connection::open(&self.rename.database).unwrap();
        let mut tables = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name <> 'hub_nats_user'",
            )
            .unwrap();
        let tables: Vec<String> = tables
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        tables
            .into_iter()
            .map(|table| {
                let mut rows = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
                let columns = rows.column_count();
                let mut rows: Vec<String> = rows
                    .query_map([], |row| {
                        (0..columns)
                            .map(|i| row.get::<_, rusqlite::types::Value>(i))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .unwrap()
                    .map(|row| format!("{:?}", row.unwrap()))
                    .collect();
                rows.sort();
                (table, rows)
            })
            .collect()
    }
}

fn run<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(work)
}

fn refused(result: Result<String>, code: &str) {
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains(code), "expected {code}, got: {err}");
}

/// Another machine enrolled under the name the serving node left.
const NODE_HUB: &str = "INSERT INTO nodes (id, name, host, platform, agent, created_at)
     VALUES ('00000000-0000-4000-8000-000000000003', 'gateway', 'h', 'linux', 1, '2026-12-18 00:00:00+00:00')";

/// An Operation the fleet admits on the node under its former name.
const OPEN_WORK: &str = "INSERT INTO operations (id, node, kind, params, status, created_at)
     VALUES ('work', (SELECT id FROM nodes WHERE name = 'gateway'), 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')";

#[test]
fn the_move_carries_every_record_and_leaves_the_vpn_hub_alone() {
    let mut f = Fixture::new();
    refused(run(f.rename.start()), "hub_rename.not_prepared");
    assert!(run(f.rename.check()).unwrap().contains("run prepare"));
    run(f.rename.prepare()).unwrap();
    assert_eq!(f.phase(), Phase::Admitted);
    assert_eq!(f.names().0, "gateway", "preparing renames nothing");
    f.rename.host.calls.clear();

    run(f.rename.start()).unwrap();
    assert_eq!(
        f.rename.host.calls,
        [
            "stop",
            "drop gateway",
            "consumer hub",
            "serve hub",
            "agent",
            "connected hub"
        ]
    );
    assert_eq!(f.phase(), Phase::Active);
    assert_eq!(f.names(), ("hub".into(), "hub".into()));
    let wire = "SELECT legacy_wire_name FROM nodes WHERE name = 'hub'";
    assert_eq!(f.one(wire), "hub", "its Agent has yet to move");
    let env = fs::read_to_string(&f.rename.host.hub_env).unwrap();
    assert_eq!(
        env,
        format!(
            "# ORBIT_SERVING_NODE=old\nAPP_KEY=synthetic=\nORBIT_SERVING_NODE=hub\nORBIT_SERVING_ADDRESS={ADDRESS}"
        )
    );
    for (query, expected) in [
        (
            "SELECT role || status FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = 'hub')",
            "hubactive",
        ),
        (
            "SELECT nats_key || wireguard_ip FROM nodes WHERE name = 'hub'",
            "UAGENT10.44.0.1",
        ),
        (
            "SELECT (SELECT name FROM nodes WHERE id = serving) FROM node_access",
            "hub",
        ),
        (
            "SELECT (SELECT name FROM nodes WHERE id = node) FROM conn_node_environments",
            "hub",
        ),
        (
            "SELECT (SELECT name FROM nodes WHERE id = node) FROM conn_node_held_sessions",
            "hub",
        ),
        (
            "SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node) FROM metrics_stack",
            "hub",
        ),
        (
            "SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node) FROM operations WHERE id = 'past'",
            "hub",
        ),
        (
            "SELECT (SELECT name FROM nodes WHERE id = requester) FROM private_dns_records",
            "hub",
        ),
        ("SELECT target_node FROM activities", "gateway"),
        (
            "SELECT COALESCE((SELECT name FROM node_names WHERE id = hub_node), hub_node) FROM vpn",
            "edge",
        ),
        (
            "SELECT (SELECT name FROM nodes WHERE id = node) FROM node_roles WHERE role = 'vpn'",
            "edge",
        ),
        (
            "SELECT CAST(COUNT(*) AS TEXT) FROM nodes WHERE name = 'gateway'",
            "0",
        ),
    ] {
        assert_eq!(f.one(query), expected, "{query}");
    }

    // The former user is retired only once nothing connects with it, and then there is no way back.
    f.rename.host.legacy = vec!["orbit-hub".into()];
    refused(run(f.rename.confirm()), "hub_rename.former_user_connected");
    assert_eq!(f.phase(), Phase::Active);
    f.rename.host.legacy.clear();
    f.rename.host.calls.clear();
    run(f.rename.confirm()).unwrap();
    assert_eq!(f.phase(), Phase::Retired);
    assert_eq!(
        f.rename.host.calls,
        ["connected hub", "broker", "forget gateway"]
    );
    refused(run(f.rename.rollback()), "hub_rename.confirmed");
    refused(run(f.rename.start()), "hub_rename.confirmed");
    f.exec(NODE_HUB);
}

/// An Agent that moved to the node's identity stays that, both ways: the rename asks for it by that alone, touches none of its
/// orders, restarts it never, and gives the node no name back on NATS.
#[test]
fn a_moved_agent_goes_on_as_the_nodes_identity() {
    const ID: &str = "00000000-0000-4000-8000-000000000001";
    let mut f = Fixture::prepared();
    f.exec("UPDATE nodes SET legacy_wire_name = NULL WHERE name = 'gateway'");
    f.rename.host.agent_as = ID.into();
    let wire = |f: &Fixture, node: &str| {
        let query = "SELECT coalesce(legacy_wire_name, 'none') FROM nodes WHERE name = ?1";
        rusqlite::Connection::open(&f.rename.database)
            .unwrap()
            .query_row(query, [node], |row| row.get::<_, String>(0))
            .unwrap()
    };
    f.rename.host.taken = 1;
    refused(run(f.rename.start()), "hub_rename.orders_open");
    f.rename.host.taken = 0;
    f.rename.host.calls.clear();
    run(f.rename.start()).unwrap();
    assert_eq!(f.rename.host.calls, ["stop", "serve hub"]);
    assert_eq!(f.names(), ("hub".into(), "hub".into()));
    assert_eq!(wire(&f, "hub"), "none");

    f.rename.host.calls.clear();
    run(f.rename.rollback()).unwrap();
    assert!(!f.rename.host.calls.contains(&"agent".to_owned()));
    assert_eq!(f.names(), (FORMER.into(), FORMER.into()));
    assert_eq!(wire(&f, FORMER), "none");

    run(f.rename.start()).unwrap();
    f.rename.host.calls.clear();
    run(f.rename.confirm()).unwrap();
    assert_eq!(f.rename.host.calls[0], format!("connected {ID}"));
}

/// Whichever step fails, the Hub serves as `gateway` again, with every record as it was and both users admitted.
#[test]
fn a_failure_at_any_step_puts_everything_back() {
    for step in ["stop", "drop", "consumer", "serve", "agent", "connected"] {
        let mut f = Fixture::prepared();
        let before = f.records();
        f.rename.host.fail = Some(step);
        refused(run(f.rename.start()), "hub_rename.rolled_back");
        assert_eq!(f.records(), before, "{step}");
        assert_eq!(f.phase(), Phase::Admitted, "{step}");
        assert_eq!(f.names(), (FORMER.into(), FORMER.into()), "{step}");
        // An Agent that never left its name may be at work, so only one that did is restarted.
        let end: &[&str] = if step == "connected" {
            &["serve gateway", "agent", "connected gateway", "forget hub"]
        } else {
            &["serve gateway", "forget hub"]
        };
        let end: Vec<String> = end.iter().map(|call| (*call).to_owned()).collect();
        assert!(
            f.rename.host.calls.ends_with(&end),
            "{step}: {:?}",
            f.rename.host.calls
        );
        // Nothing of the failed attempt stands in the way of the next one.
        run(f.rename.start()).unwrap();
    }
}

#[test]
fn a_rollback_restores_a_started_or_cut_off_move() {
    let mut f = Fixture::prepared();
    refused(run(f.rename.rollback()), "hub_rename.not_started");
    let before = f.records();
    run(f.rename.start()).unwrap();
    // What the Hub recorded since stays.
    f.exec(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
            VALUES ('since', (SELECT id FROM nodes WHERE name = 'hub'), 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')",
    );
    f.rename.host.calls.clear();
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    f.exec("UPDATE operations SET status = 'succeeded'");
    f.rename.host.taken = 1;
    refused(run(f.rename.rollback()), "hub_rename.orders_open");
    f.rename.host.taken = 0;
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    f.exec("UPDATE operations SET status = 'succeeded'");
    run(f.rename.rollback()).unwrap();
    assert_eq!(
        f.one("SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node) FROM operations WHERE id = 'since'"),
        "gateway"
    );
    f.exec("DELETE FROM operations WHERE id = 'since'");
    assert_eq!(f.records(), before);
    assert_eq!(f.phase(), Phase::Admitted);

    // A run that dies leaves its journal; the database may or may not be renamed by then.
    let mut journal = run(f.rename.inspect()).unwrap();
    f.rename.record(&mut journal, Stage::Starting).unwrap();
    refused(run(f.rename.start()), "hub_rename.interrupted");
    run(f.rename.rollback()).unwrap();
    run(f.rename.start()).unwrap();
    let mut journal = f.rename.journal().unwrap().unwrap();
    f.rename.record(&mut journal, Stage::Starting).unwrap();
    set_env_value(&f.rename.agent_env, AGENT_NODE, "gateway").unwrap();
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.records(), before);
    assert_eq!(f.names(), (FORMER.into(), FORMER.into()));
}

#[test]
fn a_taken_name_or_open_work_refuses_before_anything_changes() {
    for (statement, code) in [
        ("INSERT INTO nodes (id, name, host, platform, agent, created_at) VALUES ('00000000-0000-4000-8000-000000000004', 'Hub', 'h', 'linux', 0, '2026-12-18 00:00:00+00:00')", "node Hub"),
        ("INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'edge'), 'hub', 'pending', '2026-12-18 00:00:00+00:00')", "role of node edge"),
        ("INSERT INTO vpn_peers VALUES ('hub', '10.44.0.9', 'k', '2026-12-18 00:00:00+00:00')", "VPN peer hub"),
        ("INSERT INTO private_dns_records (kind, name, address) VALUES ('record', 'hub.orbit', '10.44.0.7')", "private DNS record hub.orbit"),
        ("INSERT INTO node_roles (node, role, status, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'gateway'), 'vpn', 'failed', '2026-12-18 00:00:00+00:00')", "hub_rename.vpn_hub"),
        ("UPDATE vpn SET hub_node = (SELECT id FROM nodes WHERE name = 'gateway')", "hub_rename.vpn_hub"),
        ("INSERT INTO hub_broker_handoff VALUES (1, 'op', 'nats://a:1', 'nats://a:1', '2026-12-18 00:00:00+00:00')", "hub_rename.broker_moving"),
        ("UPDATE nodes SET wireguard_ip = '10.44.0.8' WHERE name = 'gateway'", "hub_rename.other_host"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', (SELECT id FROM nodes WHERE name = 'gateway'), 'tool.install', '{}', 'queued', '2026-12-18 00:00:00+00:00')", "hub_rename.operations_open"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', '*', 'node.converge', '{\"nodes\":[\"edge\",\"gateway\"]}', 'running', '2026-12-18 00:00:00+00:00')", "node.converge op"),
    ] {
        let mut f = Fixture::prepared();
        f.exec(statement);
        let before = f.records();
        refused(run(f.rename.start()), code);
        assert_eq!(f.records(), before);
        assert!(f.rename.host.calls.is_empty(), "{code}: {:?}", f.rename.host.calls);
        f.rename.refuse_open().unwrap();
        assert_eq!(f.one("SELECT CAST(COUNT(*) AS TEXT) FROM hub_rename"), "0");
    }
    // An answer that already points at the serving host is its own.
    let mut f = Fixture::prepared();
    f.exec(&format!("INSERT INTO private_dns_records (kind, name, address) VALUES ('record', 'hub.orbit', '{ADDRESS}')"));
    f.rename.host.orders = 1;
    refused(run(f.rename.start()), "hub_rename.orders_open");
    f.rename.host.orders = 0;
    run(f.rename.start()).unwrap();
}

/// No rename without a whole copy of the stopped Hub's database that still knows the node by its former name.
#[test]
fn the_rename_needs_a_verified_snapshot() {
    let f = Fixture::prepared();
    let mut rename = f.rename;
    let mut journal = run(rename.inspect()).unwrap();
    assert!(run(rename.verify_snapshot(&journal)).is_err());
    let snapshot = run(rename.snapshot("gateway")).unwrap();
    assert_eq!(fs::metadata(&snapshot.path).unwrap().mode() & 0o777, 0o600);
    journal.snapshot = Some(snapshot.clone());
    run(rename.verify_snapshot(&journal)).unwrap();
    journal.from = "other".into();
    let err = run(rename.verify_snapshot(&journal)).unwrap_err();
    assert!(format!("{err:#}").contains("hub_rename.snapshot_failed"));
    journal.from = "gateway".into();
    let mut bytes = fs::read(&snapshot.path).unwrap();
    bytes.truncate(bytes.len() / 2);
    fs::write(&snapshot.path, bytes).unwrap();
    assert!(run(rename.verify_snapshot(&journal)).is_err());
}

#[test]
fn an_external_broker_must_admit_the_new_user_before_the_hub_connects_with_it() {
    let mut f = Fixture::new();
    f.rename.host.external = true;
    assert!(run(f.rename.prepare()).unwrap().contains("full true"));
    assert_eq!(f.phase(), Phase::Admitted);
    refused(run(f.rename.start()), "hub_rename.nats_not_admitted");
    assert_eq!(f.phase(), Phase::Admitted);
    f.rename.host.running = Phase::Admitted;
    run(f.rename.start()).unwrap();

    // The move is not confirmed before the broker of the other host refuses the former user, however often it is asked.
    f.rename.host.calls.clear();
    for _ in 0..2 {
        refused(run(f.rename.confirm()), "hub_rename.retirement_pending");
        assert_eq!(f.phase(), Phase::Retired);
        refused(run(f.rename.rollback()), "hub_rename.confirmed");
        assert!(!f.rename.host.calls.contains(&"forget gateway".to_owned()));
    }
    f.rename.host.running = Phase::Retired;
    run(f.rename.confirm()).unwrap();
    assert!(f.rename.host.calls.contains(&"forget gateway".to_owned()));
}

#[test]
fn a_broker_that_fails_to_take_its_users_keeps_the_phase_it_runs_on() {
    let mut f = Fixture::new();
    f.rename.host.fail = Some("broker");
    refused(run(f.rename.prepare()), "hub_rename.broker_failed");
    assert_eq!(f.phase(), Phase::Legacy);
    run(f.rename.prepare()).unwrap();
    run(f.rename.start()).unwrap();
    f.rename.host.fail = Some("broker");
    refused(run(f.rename.confirm()), "hub_rename.broker_failed");
    assert_eq!(f.phase(), Phase::Active);
    run(f.rename.rollback()).unwrap();
}

/// A run that ended between the broker's new config and its restart leaves a config that matches and a broker that
/// still runs on the one before.
#[test]
fn a_broker_that_never_restarted_on_its_config_is_restarted_by_the_next_run() {
    let mut f = Fixture::new();
    f.exec("INSERT INTO hub_nats_user VALUES (1, 'admitted', 't')");
    f.rename.host.config = Phase::Admitted;
    run(f.rename.prepare()).unwrap();
    assert_eq!(f.rename.host.running, Phase::Admitted);
    run(f.rename.start()).unwrap();

    let mut journal = f.rename.journal().unwrap().unwrap();
    f.rename.record(&mut journal, Stage::Confirming).unwrap();
    f.exec("UPDATE hub_nats_user SET phase = 'retired'");
    f.rename.host.config = Phase::Retired;
    f.rename.host.calls.clear();
    run(f.rename.confirm()).unwrap();
    assert_eq!(
        f.rename.host.calls,
        ["broker", "broker restart", "forget gateway"]
    );
    assert_eq!(f.rename.host.running, Phase::Retired);
}

/// The name the serving node left is its own until the move is over: nobody takes it, however the node is recorded.
#[test]
fn the_other_name_is_reserved_until_the_move_is_over() {
    let taken = |f: &Fixture, statement: &str| {
        rusqlite::Connection::open(&f.rename.database)
            .unwrap()
            .execute_batch(statement)
            .is_err_and(|err| err.to_string().contains("node.name_reserved"))
    };
    let mut f = Fixture::prepared();
    let before = f.records();
    run(f.rename.start()).unwrap();
    assert!(taken(&f, NODE_HUB));
    assert!(taken(
        &f,
        "UPDATE nodes SET name = 'Gateway' WHERE name = 'edge'"
    ));
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.records(), before);

    // Even past the reservation, a node that is not the serving one is neither taken for it nor cleaned up after.
    run(f.rename.start()).unwrap();
    f.exec("DELETE FROM hub_rename");
    f.exec(NODE_HUB);
    f.rename.host.calls.clear();
    assert!(run(f.rename.rollback()).is_err());
    assert_eq!(f.names(), ("hub".into(), "hub".into()));
    assert_eq!(
        f.one("SELECT name FROM nodes WHERE wireguard_ip = '10.44.0.1'"),
        "hub"
    );
    assert_eq!(f.rename.host.calls.last().unwrap(), "serve hub");
    assert_eq!(f.phase(), Phase::Active);
    run(f.rename.confirm()).unwrap();
    assert!(
        !f.rename
            .host
            .calls
            .iter()
            .any(|call| call.starts_with("forget"))
    );
}

/// From the reservation until both identities are verified the Hub admits nothing that involves the node, and no way
/// back takes the name from under work that is open.
#[test]
fn work_is_never_renamed_away_under() {
    let mut f = Fixture::prepared();
    run(f.rename.start()).unwrap();
    assert_eq!(
        f.rename.host.admitted,
        [false],
        "paused until the Agent is back"
    );
    f.exec(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES ('fleet', '*', 'node.converge', '{\"nodes\":[\"edge\",\"hub\"]}', 'running', '2026-12-18 00:00:00+00:00')"
    );

    // The run was cut off after the Hub began to serve, and the fleet went on.
    for stage in [Stage::Starting, Stage::Started] {
        let mut journal = f.rename.journal().unwrap().unwrap();
        f.rename.record(&mut journal, stage).unwrap();
        let before = f.records();
        f.rename.host.calls.clear();
        refused(run(f.rename.rollback()), "hub_rename.operations_open");
        assert!(f.rename.host.calls.is_empty());
        assert_eq!(f.records(), before);
        assert_eq!(f.names().0, "hub");
    }
    f.exec("DELETE FROM operations WHERE id = 'fleet'");
    f.rename.host.taken = 1;
    refused(run(f.rename.rollback()), "hub_rename.orders_open");
    f.rename.host.taken = 0;
    // An order the Agent never took goes with the name.
    f.rename.host.orders = 1;
    run(f.rename.rollback()).unwrap();
    assert!(f.rename.host.calls.contains(&"drop hub".to_owned()));
    assert_eq!(
        f.rename.host.admitted,
        [false, false],
        "paused on the way back too"
    );
    f.exec(OPEN_WORK);
}

/// The broker does not answer the cleanup, and the fleet goes on under the former name. The retry deletes what is left
/// and touches neither the Hub nor the Agent.
#[test]
fn a_retried_cleanup_interrupts_no_work() {
    let mut f = Fixture::prepared();
    let before = f.records();
    run(f.rename.start()).unwrap();
    f.rename.host.fail = Some("forget");
    refused(run(f.rename.rollback()), "forget failed");
    assert_eq!(f.names(), (FORMER.into(), FORMER.into()));
    refused(run(f.rename.start()), "hub_rename.interrupted");
    refused(run(f.rename.confirm()), "hub_rename.interrupted");

    f.exec(OPEN_WORK);
    f.rename.host.taken = 1;
    f.rename.host.calls.clear();
    f.rename.host.fail = Some("forget");
    refused(run(f.rename.rollback()), "forget failed");
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.rename.host.calls, ["forget hub", "forget hub"]);
    f.exec("DELETE FROM operations WHERE id = 'work'");
    assert_eq!(f.records(), before);
}

/// A way back that has to stop the Hub once more checks the name the node has by then, not the one it had.
#[test]
fn a_retried_way_back_waits_for_work_under_the_former_name() {
    let mut f = Fixture::prepared();
    run(f.rename.start()).unwrap();
    f.rename.host.fail = Some("connected");
    refused(run(f.rename.rollback()), "connected failed");
    let paused = rusqlite::Connection::open(&f.rename.database)
        .unwrap()
        .execute_batch(OPEN_WORK)
        .unwrap_err();
    assert!(paused.to_string().contains("hub_rename.in_progress"));

    f.rename.host.calls.clear();
    f.rename.host.taken = 1;
    refused(run(f.rename.rollback()), "hub_rename.orders_open");
    f.rename.host.taken = 0;
    f.exec("UPDATE hub_rename SET paused = 0");
    f.exec(OPEN_WORK);
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    f.exec("DELETE FROM operations WHERE id = 'work'");
    run(f.rename.rollback()).unwrap();
}

/// An order the Agent takes just before the Hub stops ends the move, and the Agent goes on with it.
#[test]
fn a_move_that_meets_late_work_leaves_the_agent_at_it() {
    let mut f = Fixture::prepared();
    let before = f.records();
    f.rename.host.taken_late = 1;
    refused(run(f.rename.start()), "hub_rename.orders_open");
    assert_eq!(f.rename.host.calls, ["stop", "serve gateway", "forget hub"]);
    assert_eq!(f.records(), before);
}

/// An order that the serving node got over the message bus and has not finished, whose Operation is over or never was.
const ON_BUS: &str = "INSERT INTO order_transports (order_id, node, transport, unfinished_until)
     SELECT 'firewall-1', id, 'bus', 4102444800 FROM nodes WHERE nats_key = 'UAGENT'";
const OFF_BUS: &str = "UPDATE order_transports SET unfinished_until = NULL";

/// No Operation is open and NATS holds nothing, but the Agent works on an order from the message bus.
#[test]
fn work_from_the_message_bus_is_never_renamed_away_under() {
    // Before the Hub stops, and just as it stops. Neither leaves a mark or restarts the Agent.
    let mut f = Fixture::prepared();
    let names = f.names();
    f.exec(ON_BUS);
    let before = f.records();
    refused(run(f.rename.start()), "hub_rename.orders_open");
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    assert_eq!(f.records(), before);
    f.exec("DELETE FROM order_transports");
    f.rename.host.late_on_bus = true;
    refused(run(f.rename.start()), "hub_rename.orders_open");
    let calls = f.rename.host.calls.clone();
    assert_eq!(
        calls,
        [
            "stop".into(),
            format!("serve {}", names.0),
            "forget hub".into()
        ]
    );
    assert_eq!(f.records(), before);
    // It ended. The order keeps its transport under the new name.
    f.exec(OFF_BUS);
    run(f.rename.start()).unwrap();
    assert_eq!(
        f.one("SELECT n.name FROM order_transports t JOIN nodes n ON n.id = t.node"),
        "hub"
    );

    // The way back, before the Hub stops and just as it stops.
    f.rename.host.calls.clear();
    f.exec("UPDATE order_transports SET unfinished_until = 4102444800");
    refused(run(f.rename.rollback()), "hub_rename.orders_open");
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    f.exec("DELETE FROM order_transports");
    f.rename.host.late_on_bus = true;
    refused(run(f.rename.rollback()), "hub_rename.orders_open");
    assert_eq!(f.rename.host.calls, ["stop", "serve hub"]);
    f.exec(OFF_BUS);
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.names(), names);
}

/// Neither way renames a node that has become the WireGuard hub.
#[test]
fn the_wireguard_hub_is_never_renamed() {
    let mut f = Fixture::prepared();
    run(f.rename.start()).unwrap();
    f.exec(
        "UPDATE node_roles SET node = (SELECT id FROM nodes WHERE name = 'hub') WHERE role = 'vpn'; UPDATE vpn SET hub_node = (SELECT id FROM nodes WHERE name = 'hub')",
    );
    let before = f.records();
    refused(run(f.rename.rollback()), "hub_rename.vpn_hub");
    assert_eq!(f.records(), before);
    run(f.rename.confirm()).unwrap();
    assert_eq!(
        f.one(
            "SELECT COALESCE((SELECT name FROM node_names WHERE id = hub_node), hub_node) FROM vpn"
        ),
        "hub"
    );
}

/// Operations a removed node called `hub` left stay that node's both ways; the serving node's own show its name.
#[test]
fn a_rollback_leaves_the_history_of_a_former_hub_alone() {
    let mut f = Fixture::prepared();
    run(f.rename.start()).unwrap();
    f.exec(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES ('since', (SELECT id FROM nodes WHERE name = 'hub'), 'node.converge', '{}', 'succeeded', '2026-12-18 00:00:00+00:00')",
    );
    run(f.rename.rollback()).unwrap();
    for (id, node) in [("former", "hub"), ("past", "gateway"), ("since", "gateway")] {
        let query = format!(
            "SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node) FROM operations WHERE id = '{id}'"
        );
        assert_eq!(f.one(&query), node, "{id}");
    }
}

#[test]
fn a_serving_node_of_another_name_keeps_it_and_only_the_user_rotates() {
    let mut f = Fixture::prepared();
    f.exec("PRAGMA foreign_keys = OFF; DELETE FROM conn_node_held_sessions; DELETE FROM conn_node_environments;
            DELETE FROM node_access; DELETE FROM node_roles WHERE node = (SELECT id FROM nodes WHERE name = 'gateway'); DELETE FROM metrics_stack;
            UPDATE nodes SET name = 'beast' WHERE name = 'gateway'");
    let env = f.rename.host.hub_env.clone();
    set_env_value(&env, SERVING_NODE, "beast").unwrap();
    let before = f.records();
    run(f.rename.start()).unwrap();
    assert_eq!(f.records(), before);
    assert_eq!(f.rename.host.calls, ["stop", "serve beast"]);
    assert_eq!(f.phase(), Phase::Active);

    // Going back to the former user stops the Hub too, so it waits for work on the node as well.
    f.exec(&OPEN_WORK.replace("gateway", "beast"));
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    f.exec("DELETE FROM operations WHERE id = 'work'");
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.phase(), Phase::Admitted);
    run(f.rename.start()).unwrap();
    run(f.rename.confirm()).unwrap();
    assert_eq!(f.phase(), Phase::Retired);
}

impl System {
    async fn has_bucket(&mut self, bucket: &str) -> bool {
        let (client, _) = self.bus().await.unwrap();
        let js = async_nats::jetstream::new(client);
        js.get_stream(format!("OBJ_{bucket}")).await.is_ok()
    }
}

/// The name that the serving node leaves is free only once a real broker has nothing under it, whichever way the move ends. What is
/// under the name that the node has then, and under its identity, stays.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_the_name_that_is_left_has_no_bucket_when_it_is_free() {
    use orbit_hub_core::nats_auth::tests::{Live, SEED, keys};

    const ID: &str = "00000000-0000-4000-8000-000000000001";
    for (confirmed, left, kept) in [(true, FORMER, "hub"), (false, "hub", FORMER)] {
        let mut f = Fixture::prepared();
        run(async {
            let users = keys().in_phase(Phase::Admitted).server_config();
            let live = Live::start_with_authorization(&[], &users).await;
            let broker = System {
                database: PathBuf::new(),
                broker: EffectiveBroker::from_env_values(Some(live.url.clone()), None),
                seed: zeroize::Zeroizing::new(SEED.into()),
                subject_prefix: "alt".into(),
                health_url: String::new(),
            };
            let (client, bus) = broker.bus().await.unwrap();
            bus.setup().await.unwrap();
            for node in [left, kept, ID] {
                for bucket in [
                    object::in_bucket("alt", node),
                    object::out_bucket("alt", node),
                ] {
                    orbit_hub_core::objects::bucket(&client, bucket)
                        .await
                        .unwrap();
                }
            }
            f.rename.host.broker = Some(broker);
            f.rename.start().await.unwrap();
            f.rename.host.calls.clear();
            if confirmed {
                f.rename.confirm().await.unwrap();
            } else {
                f.rename.rollback().await.unwrap();
            }
            let calls = &f.rename.host.calls;
            assert_eq!(*calls.last().unwrap(), format!("forget {left}"));
            assert_eq!(f.one("SELECT count(*) || '' FROM hub_rename"), "0");
            let broker = f.rename.host.broker.as_mut().unwrap();
            for node in [kept, ID] {
                for bucket in [
                    object::in_bucket("alt", node),
                    object::out_bucket("alt", node),
                ] {
                    assert!(broker.has_bucket(&bucket).await, "{bucket}");
                }
            }
        });
    }
}

/// The guard before the Hub changes its user, against a real broker: it holds until the broker runs with both users.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_guard_passes_only_once_the_broker_admits_the_new_user() {
    use orbit_hub_core::nats_auth::tests::{Live, SEED, keys};
    let host = |live: &Live| System {
        database: PathBuf::new(),
        broker: EffectiveBroker::from_env_values(Some(live.url.clone()), None),
        seed: zeroize::Zeroizing::new(SEED.into()),
        subject_prefix: "alt".into(),
        health_url: String::new(),
    };
    let former = Live::start(&[]).await;
    assert!(!host(&former).admits(Phase::Active).await.unwrap());

    let both = keys().in_phase(Phase::Admitted).server_config();
    let live = Live::start_with_authorization(&[], &both).await;
    let mut host = host(&live);
    assert!(host.admits(Phase::Active).await.unwrap());
    assert!(host.admits(Phase::Admitted).await.unwrap());
    // The fixture's own connection has no client name and still counts.
    let former = host.legacy_connections().await.unwrap();
    assert!(former.contains(&"(unnamed)".to_owned()), "{former:?}");

    // Once retired, the broker refuses the former user. One that does not answer has refused nobody.
    let hub = keys().in_phase(Phase::Retired).server_config();
    let retired = Live::boot_with_user(&hub, &keys().in_phase(Phase::Retired).connect_seed()).await;
    let mut asks = self::System {
        broker: EffectiveBroker::from_env_values(Some(retired.url.clone()), None),
        ..host
    };
    assert!(asks.admits(Phase::Retired).await.unwrap());
    assert!(!asks.admits(Phase::Legacy).await.unwrap());
    drop(retired);
    assert!(asks.admits(Phase::Legacy).await.is_err());
}
