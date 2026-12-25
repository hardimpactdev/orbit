use std::collections::BTreeMap;

use super::*;

const ADDRESS: &str = "10.44.0.1";
const UNIT: &str = "orbit-hub.service";
const AGENT_KEY: &str = "UAGENT";

/// A host whose units, broker and Agent are only what the test says; it notes each call and fails the one named.
#[derive(Default)]
struct Fake {
    hub_env: PathBuf,
    /// Another host runs the broker.
    external: bool,
    broker_admits_hub: bool,
    fail: Option<&'static str>,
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
    async fn stop_hub(&mut self, _: &str) -> Result<()> {
        self.call("stop", "")
    }
    async fn start_hub(&mut self, _: &str) -> Result<()> {
        let node = env_value(&self.hub_env, SERVING_NODE)?.unwrap();
        self.call("serve", &node)
    }
    async fn restart_agent(&mut self, _: &str) -> Result<()> {
        self.call("agent", "")
    }
    async fn converge_broker(&mut self) -> Result<bool> {
        self.call("broker", "")?;
        self.broker_admits_hub |= !self.external;
        Ok(!self.external)
    }
    async fn admits(&mut self, phase: Phase) -> Result<()> {
        ensure!(
            !phase.connects_as_hub() || self.broker_admits_hub,
            "Authorization Violation"
        );
        Ok(())
    }
    async fn unfinished_orders(&mut self, _: &str) -> Result<u64> {
        Ok(self.orders)
    }
    async fn add_node(&mut self, node: &str) -> Result<()> {
        self.call("consumer", node)
    }
    async fn forget_node(&mut self, node: &str) -> Result<()> {
        self.call("forget", node)
    }
    async fn await_agent(&mut self, node: &str, nats_key: &str) -> Result<()> {
        assert_eq!(nats_key, AGENT_KEY);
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
            crate::app::tool(path.to_str().unwrap(), None).scope(async || {
                crate::app::migrate().await.unwrap();
                laravel::db::default_connection().unwrap().close().await;
            }),
        );
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = ON;
             INSERT INTO nodes (name, host, platform, agent, wireguard_ip, nats_key, seal_key, created_at) VALUES
               ('gateway', 'h', 'linux', 1, '{ADDRESS}', '{AGENT_KEY}', 'seal', '2026-12-18 00:00:00+00:00'),
               ('edge', 'e', 'linux', 1, '10.44.0.2', 'UEDGE', 'seal-2', '2026-12-18 00:00:00+00:00');
             INSERT INTO node_roles (node, role, status, created_at) VALUES
               ('gateway', 'gateway', 'active', '2026-12-18 00:00:00+00:00'), ('edge', 'vpn', 'active', '2026-12-18 00:00:00+00:00');
             INSERT INTO node_access (consumer, serving, created_at) VALUES ('edge', 'gateway', '2026-12-18 00:00:00+00:00');
             INSERT INTO vpn (id, address, listen_port, domain, hub_node, updated_at)
               VALUES (1, '10.44.0.2/24', 51820, 'orbit', 'edge', '2026-12-18 00:00:00+00:00');
             INSERT INTO conn_node_environments
                 (node, environment_id, label, url, admin_session, created_at, updated_at)
               VALUES ('gateway', 'env', 'l', 'u', 's', '2026-12-18 00:00:00+00:00', '2026-12-18 00:00:00+00:00');
             INSERT INTO conn_node_held_sessions (node, consumer, label, status, created_at, updated_at)
               VALUES ('gateway', 'edge', 'held', 'issuing', '2026-12-18 00:00:00+00:00', '2026-12-18 00:00:00+00:00');
             INSERT INTO metrics_stack (id, node, domain, deployment) VALUES (1, 'gateway', 'm.orbit', 'd');
             INSERT INTO operations (id, node, kind, params, status, created_at)
               VALUES ('past', 'gateway', 'node.converge', '{{}}', 'succeeded', '2026-12-18 00:00:00+00:00');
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
            database,
            address: ADDRESS.into(),
            agent_env,
            agent_unit: "orbit-agent.service".into(),
            host: Fake {
                hub_env,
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
            "consumer hub",
            "serve hub",
            "agent",
            "connected hub"
        ]
    );
    assert_eq!(f.phase(), Phase::Active);
    assert_eq!(f.names(), ("hub".into(), "hub".into()));
    let env = fs::read_to_string(&f.rename.host.hub_env).unwrap();
    assert_eq!(
        env,
        format!(
            "# ORBIT_SERVING_NODE=old\nAPP_KEY=synthetic=\nORBIT_SERVING_NODE=hub\nORBIT_SERVING_ADDRESS={ADDRESS}"
        )
    );
    for (query, expected) in [
        (
            "SELECT role || status FROM node_roles WHERE node = 'hub'",
            "hubactive",
        ),
        (
            "SELECT nats_key || wireguard_ip FROM nodes WHERE name = 'hub'",
            "UAGENT10.44.0.1",
        ),
        ("SELECT serving FROM node_access", "hub"),
        ("SELECT node FROM conn_node_environments", "hub"),
        ("SELECT node FROM conn_node_held_sessions", "hub"),
        ("SELECT node FROM metrics_stack", "hub"),
        ("SELECT node FROM operations", "hub"),
        ("SELECT target_node FROM activities", "gateway"),
        ("SELECT hub_node FROM vpn", "edge"),
        ("SELECT node FROM node_roles WHERE role = 'vpn'", "edge"),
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
}

/// Whichever step fails, the Hub serves as `gateway` again, with every record as it was and both users admitted.
#[test]
fn a_failure_at_any_step_puts_everything_back() {
    for step in ["stop", "consumer", "serve", "agent", "connected"] {
        let mut f = Fixture::prepared();
        let before = f.records();
        f.rename.host.fail = Some(step);
        refused(run(f.rename.start()), "hub_rename.rolled_back");
        assert_eq!(f.records(), before, "{step}");
        assert_eq!(f.phase(), Phase::Admitted, "{step}");
        assert_eq!(f.names(), ("gateway".into(), "gateway".into()), "{step}");
        let end = [
            "stop",
            "serve gateway",
            "agent",
            "connected gateway",
            "forget hub",
        ];
        assert!(
            f.rename.host.calls.ends_with(&end.map(String::from)),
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
            VALUES ('since', 'hub', 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')",
    );
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    f.exec("UPDATE operations SET status = 'succeeded'");
    run(f.rename.rollback()).unwrap();
    assert_eq!(
        f.one("SELECT node FROM operations WHERE id = 'since'"),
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
    assert_eq!(f.names(), ("gateway".into(), "gateway".into()));
}

#[test]
fn a_taken_name_or_open_work_refuses_before_anything_changes() {
    for (statement, code) in [
        ("INSERT INTO nodes (name, host, platform, agent, created_at) VALUES ('Hub', 'h', 'linux', 0, '2026-12-18 00:00:00+00:00')", "node Hub"),
        ("INSERT INTO node_roles (node, role, status, created_at) VALUES ('edge', 'hub', 'pending', '2026-12-18 00:00:00+00:00')", "role of node edge"),
        ("INSERT INTO vpn_peers VALUES ('hub', '10.44.0.9', 'k', '2026-12-18 00:00:00+00:00')", "VPN peer hub"),
        ("INSERT INTO private_dns_records (kind, name, address) VALUES ('record', 'hub.orbit', '10.44.0.7')", "private DNS record hub.orbit"),
        ("UPDATE metrics_stack SET node = 'hub'", "a record in metrics_stack"),
        ("INSERT INTO hub_broker_handoff VALUES (1, 'op', 'nats://a:1', 'nats://a:1', '2026-12-18 00:00:00+00:00')", "hub_rename.broker_moving"),
        ("UPDATE nodes SET wireguard_ip = '10.44.0.8' WHERE name = 'gateway'", "hub_rename.other_host"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', 'gateway', 'tool.install', '{}', 'queued', '2026-12-18 00:00:00+00:00')", "hub_rename.operations_open"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', '*', 'node.converge', '{\"nodes\":[\"edge\",\"gateway\"]}', 'running', '2026-12-18 00:00:00+00:00')", "node.converge op"),
    ] {
        let mut f = Fixture::prepared();
        f.exec(statement);
        let before = f.records();
        refused(run(f.rename.start()), code);
        assert_eq!(f.records(), before);
        assert!(f.rename.host.calls.is_empty(), "{code}: {:?}", f.rename.host.calls);
        assert!(f.rename.journal().unwrap().is_none());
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
    f.rename.host.broker_admits_hub = true;
    run(f.rename.start()).unwrap();
    assert!(run(f.rename.confirm()).unwrap().contains("full true"));
    assert_eq!(f.phase(), Phase::Retired);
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

/// The serving node may also be the WireGuard hub: it stays that hub under its new name.
#[test]
fn a_serving_node_that_is_the_vpn_hub_stays_it() {
    let mut f = Fixture::prepared();
    f.exec("UPDATE node_roles SET node = 'gateway' WHERE role = 'vpn'; UPDATE vpn SET hub_node = 'gateway'");
    let before = f.records();
    run(f.rename.start()).unwrap();
    assert_eq!(
        f.one("SELECT hub_node || address FROM vpn"),
        "hub10.44.0.2/24"
    );
    assert_eq!(
        f.one("SELECT node || status FROM node_roles WHERE role = 'vpn'"),
        "hubactive"
    );
    run(f.rename.rollback()).unwrap();
    assert_eq!(f.records(), before);
}

#[test]
fn a_serving_node_of_another_name_keeps_it_and_only_the_user_rotates() {
    let mut f = Fixture::prepared();
    f.exec("PRAGMA foreign_keys = OFF; DELETE FROM conn_node_held_sessions; DELETE FROM conn_node_environments;
            DELETE FROM node_access; DELETE FROM node_roles WHERE node = 'gateway'; DELETE FROM metrics_stack;
            UPDATE nodes SET name = 'beast' WHERE name = 'gateway'");
    let env = f.rename.host.hub_env.clone();
    set_env_value(&env, SERVING_NODE, "beast").unwrap();
    let before = f.records();
    run(f.rename.start()).unwrap();
    assert_eq!(f.records(), before);
    assert_eq!(f.rename.host.calls, ["stop", "serve beast"]);
    assert_eq!(f.phase(), Phase::Active);
    run(f.rename.confirm()).unwrap();
    assert_eq!(f.phase(), Phase::Retired);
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
    let err = host(&former).admits(Phase::Active).await.unwrap_err();
    assert!(format!("{err:#}").contains("did not admit orbit-nats-user:hub"));

    let both = keys().in_phase(Phase::Admitted).server_config();
    let live = Live::start_with_authorization(&[], &both).await;
    let mut host = host(&live);
    host.admits(Phase::Active).await.unwrap();
    host.admits(Phase::Admitted).await.unwrap();
    // The fixture's own connection has no client name and still counts.
    let former = host.legacy_connections().await.unwrap();
    assert!(former.contains(&"(unnamed)".to_owned()), "{former:?}");
}
