use super::*;
use base64::Engine as _;

const HUB: &str = "hub";
const HUB_ADDRESS: &str = "10.44.0.1";

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

fn identity(name: &str, agent: bool, seal_key: Option<&str>) -> NodeIdentity {
    NodeIdentity {
        name: name.into(),
        host: HUB_ADDRESS.into(),
        platform: "linux".into(),
        agent,
        wireguard_ip: Some(HUB_ADDRESS.into()),
        seal_key: seal_key.map(str::to_owned),
    }
}

fn serving() -> ServingHub {
    ServingHub {
        node: Some(HUB.into()),
        address: Some(HUB_ADDRESS.into()),
    }
}

fn keys() -> nats_auth::Keys {
    let seed = format!(
        "base64:{}",
        base64::engine::general_purpose::STANDARD.encode([7u8; 32])
    );
    nats_auth::Keys::from_seed(&seed).unwrap()
}

/// A migrated Hub database with the agentless serving Hub and a managed node that never checked in.
fn hub_database(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("orbit.db");
    let app = crate::app::tool(
        path.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        db::access::insert_operator_node(HUB, HUB_ADDRESS, "linux", chrono::Utc::now())
            .await
            .unwrap();
        db::insert_node("managed", "10.0.0.9", &[], chrono::Utc::now())
            .await
            .unwrap();
    }));
    path
}

/// What adoption could have written: the `nats` rows and the broker settings row.
fn written(path: &Path) -> (i64, i64) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let count = |sql: &str| conn.query_row(sql, [], |row| row.get(0)).unwrap();
    (
        count("SELECT COUNT(*) FROM node_roles WHERE role = 'nats'"),
        count("SELECT COUNT(*) FROM hub_broker_settings"),
    )
}

/// Every node, role and broker settings row, as text.
fn snapshot(path: &Path) -> String {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(
        "SELECT (SELECT group_concat(name || host || agent || ifnull(seal_key, '') || ifnull(wireguard_ip, ''), ';')
                 FROM nodes)
             || '|' || ifnull((SELECT group_concat(node || role || status, ';') FROM node_roles), '')
             || '|' || ifnull((SELECT group_concat(owner || hub_url, ';') FROM hub_broker_settings), '')",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn environment(path: &Path, hub_url: &str) -> Inputs {
    Inputs {
        db_path: path.to_owned(),
        broker: EffectiveBroker::from_env_values(Some(hub_url.into()), None),
        keys: keys(),
        subject_prefix: "orbit".into(),
        realtime_url: None,
        root_certificate: None,
    }
}

#[test]
fn broker_adopt_parses_its_arguments() {
    let args = AdoptArgs::parse(&strings(&[
        "--node",
        "hub",
        "--owner",
        "hub",
        "--hub-url",
        "nats://127.0.0.1:4222",
        "--agent-url",
        "nats://10.44.0.1:4222",
    ]))
    .unwrap();
    assert_eq!(args.node, "hub");
    assert_eq!(args.owner, Some(BrokerOwner::Hub));
    assert_eq!(args.hub_url.as_deref(), Some("nats://127.0.0.1:4222"));
    assert_eq!(args.agent_url.as_deref(), Some("nats://10.44.0.1:4222"));
    for bad in [
        &[][..],
        &["--node"][..],
        &["--node", "a.b"][..],
        &["--node", "hub", "--owner", "somebody"][..],
        &["--node", "hub", "--restart"][..],
    ] {
        assert!(AdoptArgs::parse(&strings(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(parse_unadopt(&strings(&["--node", "hub"])).unwrap(), "hub");
    assert!(parse_unadopt(&strings(&["hub"])).is_err());
}

#[test]
fn broker_adopt_reads_a_managed_node_through_its_agent_and_the_serving_hub_locally() {
    let managed = host_read(&identity("broker-1", true, Some("seal")), &serving()).unwrap();
    assert!(!managed.local);
    assert_eq!(managed.seal_key.as_deref(), Some("seal"));

    let local = host_read(&identity(HUB, false, None), &serving()).unwrap();
    assert!(local.local);
    assert_eq!(local.seal_key, None);

    let err = host_read(&identity("broker-1", true, None), &serving()).unwrap_err();
    assert!(
        err.to_string().contains("broker.adopt_not_checked_in"),
        "{err}"
    );

    let mut mac = identity("mac", true, Some("seal"));
    mac.platform = "macos".into();
    let err = host_read(&mac, &serving()).unwrap_err();
    assert!(err.to_string().contains("broker.adopt_not_linux"), "{err}");
}

#[test]
fn broker_adopt_refuses_a_remote_agentless_node() {
    for (node, serving) in [
        ("other-hub", serving()),
        (HUB, ServingHub::default()),
        (
            HUB,
            ServingHub {
                node: Some(HUB.into()),
                address: Some("10.44.0.99".into()),
            },
        ),
    ] {
        let err = host_read(&identity(node, false, None), &serving).unwrap_err();
        assert!(
            err.to_string().contains("broker.adopt_remote_agentless"),
            "{err}"
        );
    }
}

/// An unreachable broker fails the probe, and the command writes nothing at all.
#[test]
fn broker_adopt_refuses_an_unreachable_broker_with_zero_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = hub_database(&dir);
    let before = snapshot(&path);
    let args = AdoptArgs::parse(&strings(&["--node", HUB])).unwrap();
    let outcome = adopt_with(
        args,
        environment(&path, "nats://127.0.0.1:1"),
        &serving(),
        Vec::new(),
    )
    .unwrap();
    assert!(!outcome.adopted());
    assert!(!outcome.report.passed);
    let service = &outcome.report.checks[1];
    assert_eq!(service.failures[0].code, "service.unreachable");
    assert_eq!(written(&path), (0, 0));
    assert_eq!(snapshot(&path), before, "the node records are untouched");
    assert!(outcome.render().contains("\"adopted\":false"));
}

#[test]
fn broker_adopt_refuses_remote_agentless_and_unknown_nodes_before_probing() {
    let dir = tempfile::tempdir().unwrap();
    let path = hub_database(&dir);
    let remote = ServingHub {
        node: Some("somewhere-else".into()),
        address: Some("10.44.0.50".into()),
    };
    let err = adopt_with(
        AdoptArgs::parse(&strings(&["--node", HUB])).unwrap(),
        environment(&path, "nats://127.0.0.1:1"),
        &remote,
        Vec::new(),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("broker.adopt_remote_agentless"),
        "{err:#}"
    );
    let err = adopt_with(
        AdoptArgs::parse(&strings(&["--node", "ghost"])).unwrap(),
        environment(&path, "nats://127.0.0.1:1"),
        &serving(),
        Vec::new(),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("broker.adopt_node_missing"),
        "{err:#}"
    );
    let err = adopt_with(
        AdoptArgs::parse(&strings(&["--node", "managed"])).unwrap(),
        environment(&path, "nats://127.0.0.1:1"),
        &serving(),
        Vec::new(),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("broker.adopt_not_checked_in"),
        "{err:#}"
    );
    assert_eq!(written(&path), (0, 0));
}

#[test]
fn broker_adopt_and_unadopt_refuse_a_database_this_release_has_not_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let path = hub_database(&dir);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("DROP INDEX node_roles_single_nats")
        .unwrap();
    let err = unadopt_at(&path, HUB.into()).unwrap_err();
    assert!(
        format!("{err:#}").contains("broker.adopt_schema"),
        "{err:#}"
    );
    let missing = dir.path().join("absent.db");
    assert!(unadopt_at(&missing, HUB.into()).is_err());
    assert!(!missing.exists(), "no database is created");
}

#[test]
fn broker_unadopt_without_an_adoption_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = hub_database(&dir);
    let err = unadopt_at(&path, HUB.into()).unwrap_err();
    assert!(
        format!("{err:#}").contains("broker.unadopt_not_adopted"),
        "{err:#}"
    );
    assert_eq!(written(&path), (0, 0));
}

/// The commands must stay off every path that changes a broker or starts the Hub's workers.
#[test]
fn broker_adopt_never_reaches_the_broker_changing_paths() {
    let source = include_str!("broker_adopt.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    for forbidden in [
        concat!("Bus", "::"),
        concat!(".set", "up("),
        concat!("ensure", "_node"),
        concat!("nats_config::", "render"),
        concat!("nats_config::", "from_env"),
        concat!("operations::", "converge"),
        concat!("mig", "rate()"),
        concat!("app::", "serve"),
        concat!("create_", "stream"),
        concat!("system", "ctl"),
        concat!("node:", "converge\""),
        concat!("set_", "role("),
        concat!("db::broker::", "put"),
    ] {
        assert!(
            !code.contains(forbidden),
            "broker_adopt.rs uses {forbidden}"
        );
    }
}
