use std::collections::BTreeMap;

use super::*;

const ADDRESS: &str = "10.44.0.1";
const UNIT: &str = "orbit-hub.service";
const AGENT_KEY: &str = "UAGENT";

/// A host whose units and Agent are only what the test says; it notes each call and fails the one named.
#[derive(Default)]
struct Fake {
    hub_env: PathBuf,
    database: PathBuf,
    hub_down: bool,
    agent_env: PathBuf,
    /// Whether the Hub admitted an Operation on the node while the Agent restarted.
    admitted: Vec<bool>,
    /// The certificates the Agent got, which end one after the other.
    certificates: u32,
    fail: Option<&'static str>,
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
        Ok(())
    }
    async fn start_hub(&mut self, _: &str) -> Result<()> {
        let node = env_value(&self.hub_env, SERVING_NODE)?.unwrap();
        self.call("serve", &node)?;
        self.hub_down = false;
        Ok(())
    }
    /// The Agent asks the Hub for a certificate under the name in its environment.
    async fn restart_agent(&mut self, _: &str) -> Result<()> {
        let node = env_value(&self.agent_env, AGENT_NODE)?.unwrap();
        self.call("agent", &node)?;
        let conn = rusqlite::Connection::open(&self.database)?;
        self.admitted.push(
            conn.execute(
                "INSERT INTO operations (id, node, kind, params, status, created_at)
                 VALUES ('probe', '*', 'node.converge', json_object('nodes', json_array(?1)), 'queued', 't')",
                [&node],
            )
            .is_ok(),
        );
        conn.execute("DELETE FROM operations WHERE id = 'probe'", [])?;
        self.certificates += 1;
        conn.execute(
            "INSERT INTO node_certificates (sha256, node, node_key, expires_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                format!("digest-{}", self.certificates),
                node,
                AGENT_KEY,
                format!("2026-12-18 00:00:{:02}+00:00", self.certificates)
            ],
        )?;
        Ok(())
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
             INSERT INTO nodes (name, host, platform, agent, wireguard_ip, node_key, seal_key, created_at) VALUES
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
             INSERT INTO operations (id, node, kind, params, status, created_at)
               VALUES ('former', 'hub', 'node.remove', '{{}}', 'succeeded', '2026-12-18 00:00:00+00:00');
             INSERT INTO private_dns_records (kind, name, address, requester)
               VALUES ('record', 'app.test', '10.44.0.7', 'gateway');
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
            "ORBIT_HUB_URL=http://10.44.0.1:8080\nORBIT_NODE=gateway\n",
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
                ..Fake::default()
            },
        };
        drop(rename.lock().unwrap());
        Self { _dir: dir, rename }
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

    fn names(&self) -> (String, String) {
        let hub = env_value(&self.rename.host.hub_env, SERVING_NODE).unwrap();
        let agent = env_value(&self.rename.agent_env, AGENT_NODE).unwrap();
        (hub.unwrap(), agent.unwrap())
    }

    /// Every row of every table but the certificates, as text.
    fn records(&self) -> BTreeMap<String, Vec<String>> {
        let conn = rusqlite::Connection::open(&self.rename.database).unwrap();
        let mut tables = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name <> 'node_certificates'",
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
const NODE_HUB: &str = "INSERT INTO nodes (name, host, platform, agent, created_at)
     VALUES ('gateway', 'h', 'linux', 1, '2026-12-18 00:00:00+00:00')";

/// An Operation the fleet admits on the node under its former name.
const OPEN_WORK: &str = "INSERT INTO operations (id, node, kind, params, status, created_at)
     VALUES ('work', 'gateway', 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')";

#[test]
fn the_move_carries_every_record_and_leaves_the_vpn_hub_alone() {
    let mut f = Fixture::new();
    assert!(run(f.rename.check()).unwrap().contains("run start"));
    assert_eq!(f.names().0, "gateway", "checking renames nothing");

    run(f.rename.start()).unwrap();
    assert_eq!(f.rename.host.calls, ["stop", "serve hub", "agent hub"]);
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
            "SELECT node_key || wireguard_ip FROM nodes WHERE name = 'hub'",
            "UAGENT10.44.0.1",
        ),
        ("SELECT serving FROM node_access", "hub"),
        ("SELECT node FROM conn_node_environments", "hub"),
        ("SELECT node FROM conn_node_held_sessions", "hub"),
        ("SELECT node FROM metrics_stack", "hub"),
        ("SELECT node FROM operations WHERE id = 'past'", "hub"),
        ("SELECT requester FROM private_dns_records", "hub"),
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

    f.rename.host.calls.clear();
    run(f.rename.confirm()).unwrap();
    assert!(f.rename.host.calls.is_empty());
    refused(run(f.rename.rollback()), "hub_rename.confirmed");
    refused(run(f.rename.start()), "hub_rename.confirmed");
    f.exec(NODE_HUB);
}

/// Whichever step fails, the Hub serves as `gateway` again, with every record as it was.
#[test]
fn a_failure_at_any_step_puts_everything_back() {
    for step in ["stop", "serve", "agent"] {
        let mut f = Fixture::new();
        let before = f.records();
        f.rename.host.fail = Some(step);
        refused(run(f.rename.start()), "hub_rename.rolled_back");
        assert_eq!(f.records(), before, "{step}");
        assert_eq!(f.names(), ("gateway".into(), "gateway".into()), "{step}");
        // An Agent that never left its name may be at work, so only one that was told another is restarted.
        let end: &[&str] = if step == "stop" {
            &["serve gateway"]
        } else {
            &["serve gateway", "agent gateway"]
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
    let mut f = Fixture::new();
    refused(run(f.rename.rollback()), "hub_rename.not_started");
    let before = f.records();
    run(f.rename.start()).unwrap();
    // What the Hub recorded since stays.
    f.exec(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
            VALUES ('since', 'hub', 'node.converge', '{}', 'running', '2026-12-18 00:00:00+00:00')",
    );
    f.rename.host.calls.clear();
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    f.exec("UPDATE operations SET status = 'succeeded'");
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    run(f.rename.rollback()).unwrap();
    assert_eq!(
        f.one("SELECT node FROM operations WHERE id = 'since'"),
        "gateway"
    );
    f.exec("DELETE FROM operations WHERE id = 'since'");
    assert_eq!(f.records(), before);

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
        ("INSERT INTO private_dns_records (kind, name, address, requester) VALUES ('record', 'x.test', '10.44.0.7', 'hub')", "a record in private_dns_records"),
        ("INSERT INTO node_roles (node, role, status, created_at) VALUES ('gateway', 'vpn', 'failed', '2026-12-18 00:00:00+00:00')", "hub_rename.vpn_hub"),
        ("UPDATE vpn SET hub_node = 'gateway'", "hub_rename.vpn_hub"),
        ("UPDATE nodes SET wireguard_ip = '10.44.0.8' WHERE name = 'gateway'", "hub_rename.other_host"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', 'gateway', 'tool.install', '{}', 'queued', '2026-12-18 00:00:00+00:00')", "hub_rename.operations_open"),
        ("INSERT INTO operations (id, node, kind, params, status, created_at)
          VALUES ('op', '*', 'node.converge', '{\"nodes\":[\"edge\",\"gateway\"]}', 'running', '2026-12-18 00:00:00+00:00')", "node.converge op"),
    ] {
        let mut f = Fixture::new();
        f.exec(statement);
        let before = f.records();
        refused(run(f.rename.start()), code);
        assert_eq!(f.records(), before);
        assert!(f.rename.host.calls.is_empty(), "{code}: {:?}", f.rename.host.calls);
        f.rename.refuse_open().unwrap();
        assert_eq!(f.one("SELECT CAST(COUNT(*) AS TEXT) FROM hub_rename"), "0");
    }
    // An answer that already points at the serving host is its own.
    let mut f = Fixture::new();
    f.exec(&format!("INSERT INTO private_dns_records (kind, name, address) VALUES ('record', 'hub.orbit', '{ADDRESS}')"));
    run(f.rename.start()).unwrap();
}

/// No rename without a whole copy of the stopped Hub's database that still knows the node by its former name.
#[test]
fn the_rename_needs_a_verified_snapshot() {
    let f = Fixture::new();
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

/// The name the serving node left is its own until the move is over: nobody takes it, however the node is recorded.
#[test]
fn the_other_name_is_reserved_until_the_move_is_over() {
    let taken = |f: &Fixture, statement: &str| {
        rusqlite::Connection::open(&f.rename.database)
            .unwrap()
            .execute_batch(statement)
            .is_err_and(|err| err.to_string().contains("node.name_reserved"))
    };
    let mut f = Fixture::new();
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
    run(f.rename.confirm()).unwrap();
}

/// From the reservation until both identities are verified the Hub admits nothing that involves the node, and no way
/// back takes the name from under work that is open.
#[test]
fn work_is_never_renamed_away_under() {
    let mut f = Fixture::new();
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
    run(f.rename.rollback()).unwrap();
    assert_eq!(
        f.rename.host.admitted,
        [false, false],
        "paused on the way back too"
    );
    f.exec(OPEN_WORK);
}

/// A way back that has to stop the Hub once more checks the name the node has by then, not the one it had.
#[test]
fn a_retried_way_back_waits_for_work_under_the_former_name() {
    let mut f = Fixture::new();
    run(f.rename.start()).unwrap();
    f.rename.host.fail = Some("agent");
    refused(run(f.rename.rollback()), "agent failed");
    let paused = rusqlite::Connection::open(&f.rename.database)
        .unwrap()
        .execute_batch(OPEN_WORK)
        .unwrap_err();
    assert!(paused.to_string().contains("hub_rename.in_progress"));

    f.rename.host.calls.clear();
    f.exec("UPDATE hub_rename SET paused = 0");
    f.exec(OPEN_WORK);
    refused(run(f.rename.rollback()), "hub_rename.operations_open");
    assert!(f.rename.host.calls.is_empty(), "{:?}", f.rename.host.calls);
    f.exec("DELETE FROM operations WHERE id = 'work'");
    run(f.rename.rollback()).unwrap();
}

/// The WireGuard hub's records name their node, so neither way renames a node that has become it.
#[test]
fn the_wireguard_hub_is_never_renamed() {
    let mut f = Fixture::new();
    run(f.rename.start()).unwrap();
    f.exec(
        "UPDATE node_roles SET node = 'hub' WHERE role = 'vpn'; UPDATE vpn SET hub_node = 'hub'",
    );
    let before = f.records();
    refused(run(f.rename.rollback()), "hub_rename.vpn_hub");
    assert_eq!(f.records(), before);
    run(f.rename.confirm()).unwrap();
    assert_eq!(f.one("SELECT hub_node FROM vpn"), "hub");
}

/// Operations a removed node called `hub` left keep its name both ways; the serving node's own move with it.
#[test]
fn a_rollback_leaves_the_history_of_a_former_hub_alone() {
    let mut f = Fixture::new();
    run(f.rename.start()).unwrap();
    f.exec(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES ('since', 'hub', 'node.converge', '{}', 'succeeded', '2026-12-18 00:00:00+00:00')",
    );
    run(f.rename.rollback()).unwrap();
    for (id, node) in [("former", "hub"), ("past", "gateway"), ("since", "gateway")] {
        let query = format!("SELECT node FROM operations WHERE id = '{id}'");
        assert_eq!(f.one(&query), node, "{id}");
    }
}

#[test]
fn a_serving_node_of_another_name_keeps_it() {
    let mut f = Fixture::new();
    let env = f.rename.host.hub_env.clone();
    set_env_value(&env, SERVING_NODE, "beast").unwrap();
    let before = f.records();
    refused(run(f.rename.start()), "hub_rename.nothing_to_rename");
    assert_eq!(f.records(), before);
    assert!(f.rename.host.calls.is_empty());
}
