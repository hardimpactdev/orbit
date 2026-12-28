use super::*;
use crate::db::broker::BrokerSettings;
use base64::Engine as _;

const HUB_NODE: &str = "hub";
const NATS_NODE: &str = "broker-1";

fn keys() -> Keys {
    let seed = format!(
        "base64:{}",
        base64::engine::general_purpose::STANDARD.encode([7u8; 32])
    );
    Keys::from_seed(&seed).unwrap()
}

fn external() -> EffectiveBroker {
    EffectiveBroker::from_stored(
        &BrokerSettings::new(
            BrokerOwner::External,
            "nats://10.8.0.5:4222",
            "nats://10.8.0.5:4222",
        )
        .unwrap(),
    )
}

fn hub_env() -> EffectiveBroker {
    EffectiveBroker::from_env_values(
        Some("nats://127.0.0.1:4222".into()),
        Some("nats://10.8.0.1:4222".into()),
    )
}

fn fleet(nats: &[&str]) -> Fleet {
    let mut seal_keys = BTreeMap::new();
    for node in nats.iter().chain([&HUB_NODE]) {
        seal_keys.insert((*node).to_owned(), format!("seal-{node}"));
    }
    Fleet {
        nats: nats.iter().map(|n| (*n).to_owned()).collect(),
        hub: vec![HUB_NODE.into()],
        seal_keys,
    }
}

fn node_target() -> Target {
    Target::Node {
        node: NATS_NODE.into(),
        owner: BrokerOwner::External,
    }
}

fn codes(check: &Check) -> Vec<&'static str> {
    check.failures.iter().map(|f| f.code).collect()
}

/// A broker installed as the `nats` role installs it, for the fleet's keys.
fn inspection(keys: &Keys) -> BrokerInspection {
    let auth = keys.authorization();
    let binary = "/opt/orbit/nats-server/2.15.2/nats-server".to_owned();
    BrokerInspection {
        unit: UNIT.into(),
        exec_start: Some(binary.clone()),
        exec_start_resolved: Some(binary.clone()),
        main_pid: Some(41),
        executable: Some(binary),
        executable_sha256: Some(nats::NATS_SERVER_LINUX_AMD64_EXECUTABLE_SHA256.into()),
        args: vec!["nats-server".into(), "-c".into(), CONFIG.into()],
        config_path: Some(CONFIG.into()),
        config_sha256: Some("c0ffee".into()),
        server_name: Some("hub-broker".into()),
        jetstream: true,
        store_dir: Some(nats::STORE_DIR.into()),
        store_owner: Some("nats".into()),
        users: auth.users().into_iter().map(str::to_owned).collect(),
        issuer: Some(auth.issuer),
        websocket_cert_file: Some("/etc/nats/ws.pem".into()),
        websocket_certificate_sha256: Some("cafe".into()),
        listeners: vec![
            "10.8.0.5:4222".parse().unwrap(),
            "10.8.0.5:4443".parse().unwrap(),
        ],
        foreign: Vec::new(),
    }
}

fn expected_listeners() -> ExpectedListeners {
    let realtime = url::Url::parse("wss://realtime.orbit:4443").unwrap();
    ExpectedListeners::of("nats://10.8.0.5:4222", Some(&realtime)).unwrap()
}

fn endpoint(url: &str, server_id: &str) -> Endpoint {
    Endpoint {
        url: url.into(),
        server_id: server_id.into(),
        server_name: "hub-broker".into(),
        version: nats::NATS_SERVER_VERSION.into(),
        tls_required: url.starts_with("tls://"),
        auth_required: true,
    }
}

fn js(storage: &[(&str, Option<&str>)]) -> Result<JetStream, String> {
    Ok(JetStream {
        storage: 4096,
        streams: storage.len(),
        expected: storage
            .iter()
            .map(|(name, s)| ((*name).to_owned(), s.map(str::to_owned)))
            .collect(),
    })
}

#[test]
fn target_parses_a_node_or_an_explicit_legacy_adoption_only() {
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        Target::parse(&args(&["--node", "broker-1"])),
        Ok(node_target())
    );
    assert_eq!(
        Target::parse(&args(&["--node", "broker-1", "--owner", "hub"])),
        Ok(Target::Node {
            node: "broker-1".into(),
            owner: BrokerOwner::Hub
        })
    );
    assert_eq!(
        Target::parse(&args(&["--legacy-colocated"])),
        Ok(Target::LegacyColocated)
    );
    for bad in [
        &[][..],
        &["--node"][..],
        &["--node", "a.b"][..],
        &["--node", "x", "--legacy-colocated"][..],
        &["--legacy-colocated", "--owner", "external"][..],
        &["--owner", "somebody", "--node", "x"][..],
        &["--seed", "x"][..],
    ] {
        assert_eq!(Target::parse(&args(bad)), Err(Target::USAGE), "{bad:?}");
    }
}

#[test]
fn owner_accepts_the_unique_named_nats_holder() {
    let (check, target) = check_owner(&external(), &fleet(&[NATS_NODE]), &node_target());
    assert_eq!(check.status, Status::Passed, "{check:?}");
    assert_eq!(
        target,
        Some((NATS_NODE.into(), format!("seal-{NATS_NODE}")))
    );
}

#[test]
fn owner_refuses_a_missing_foreign_or_duplicate_holder_and_a_wrong_owner() {
    for (nats, broker, code) in [
        (&[][..], external(), "owner.no_nats_holder"),
        (&["other"][..], external(), "owner.other_nats_holder"),
        (
            &[NATS_NODE, "other"][..],
            external(),
            "owner.many_nats_holders",
        ),
        (&[NATS_NODE][..], hub_env(), "owner.mismatch"),
    ] {
        let (check, target) = check_owner(&broker, &fleet(nats), &node_target());
        assert_eq!(check.status, Status::Failed);
        assert!(codes(&check).contains(&code), "{code}: {check:?}");
        assert_eq!(target, None);
    }
    let mut unsealed = fleet(&[NATS_NODE]);
    unsealed.seal_keys.remove(NATS_NODE);
    let (check, target) = check_owner(&external(), &unsealed, &node_target());
    assert_eq!(codes(&check), vec!["owner.not_checked_in"]);
    assert_eq!(target, None);
}

#[test]
fn legacy_colocated_adoption_targets_the_hub_node_only_when_no_node_holds_nats() {
    let (check, target) = check_owner(&hub_env(), &fleet(&[]), &Target::LegacyColocated);
    assert_eq!(check.status, Status::Passed, "{check:?}");
    assert_eq!(target, Some((HUB_NODE.into(), format!("seal-{HUB_NODE}"))));

    let (check, target) = check_owner(&hub_env(), &fleet(&[NATS_NODE]), &Target::LegacyColocated);
    assert_eq!(codes(&check), vec!["owner.nats_holder_present"]);
    assert_eq!(target, None);

    let (check, _) = check_owner(&external(), &fleet(&[]), &Target::LegacyColocated);
    assert_eq!(codes(&check), vec!["owner.mismatch"]);

    let mut two = fleet(&[]);
    two.hub.push("hub-2".into());
    let (check, target) = check_owner(&hub_env(), &two, &Target::LegacyColocated);
    assert_eq!(codes(&check), vec!["owner.no_single_hub"]);
    assert_eq!(target, None);
}

#[test]
fn read_fleet_reads_holders_and_leaves_the_database_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orbit.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        // The Hub's node still records its role under the former name.
        conn.execute_batch(&format!(
            "CREATE TABLE nodes (id TEXT PRIMARY KEY, name TEXT, seal_key TEXT, version TEXT);
             CREATE TABLE node_roles (node TEXT, role TEXT, status TEXT, created_at TEXT);
             INSERT INTO nodes VALUES ('id-hub', 'hub', 'seal-hub', '1'), ('id-1', 'broker-1', 'seal-b', '1'),
                                      ('id-ghost', 'ghost', NULL, NULL);
             INSERT INTO node_roles VALUES ('id-hub', '{}', 'active', ''),
                                           ('id-1', 'nats', 'active', ''),
                                           ('id-ghost', 'nats', 'failed', ''),
                                           ('id-hub', 'vpn', 'active', '');",
            orbit_proto::LEGACY_HUB_ROLE
        ))
        .unwrap();
    }
    // SQLite may leave its WAL index beside the file for a reader; the data must not change and no WAL frame may
    // be written.
    let data = || std::fs::read(&path).unwrap();
    let wal = || std::fs::metadata(dir.path().join("orbit.db-wal")).map_or(0, |m| m.len());
    let (before, wal_before) = (data(), wal());
    let fleet = read_fleet(&path).unwrap();
    // Every `nats` row counts, a failed one on a node that never checked in too: the singleton index keeps one.
    assert_eq!(fleet.nats, vec!["broker-1".to_owned(), "ghost".to_owned()]);
    assert_eq!(fleet.hub, vec!["hub".to_owned()]);
    assert_eq!(
        fleet.seal_keys.get("broker-1").map(String::as_str),
        Some("seal-b")
    );
    assert_eq!(data(), before, "the probe's read changes no data");
    assert_eq!(wal(), wal_before, "the probe's read writes no WAL frame");

    let missing = dir.path().join("absent.db");
    assert!(read_fleet(&missing).is_err());
    assert!(!missing.exists(), "the probe creates no database");
}

/// The probe hashes the executable of the running process, so the pin it compares must be the executable's and not
/// the release archive's.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_server_is_the_pinned_executable() {
    let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
        .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
    let mut running = inspection(&keys());
    running.executable_sha256 =
        Some(orbit_broker_inspect::sha256_file(Path::new(&binary)).unwrap());
    assert_eq!(check_service(&running).status, Status::Passed);
}

#[test]
fn service_passes_the_pinned_unit_and_names_each_mismatch() {
    let keys = keys();
    assert_eq!(check_service(&inspection(&keys)).status, Status::Passed);

    let mut stopped = inspection(&keys);
    stopped.main_pid = None;
    assert_eq!(codes(&check_service(&stopped)), vec!["service.inactive"]);

    let mut foreign = inspection(&keys);
    foreign.exec_start = Some("/usr/bin/other".into());
    assert_eq!(
        codes(&check_service(&foreign)),
        vec!["service.foreign_program"]
    );

    let mut swapped = inspection(&keys);
    swapped.executable = Some("/usr/local/bin/nats-server".into());
    swapped.executable_sha256 = Some("0".repeat(64));
    assert_eq!(
        codes(&check_service(&swapped)),
        vec!["service.executable_mismatch", "service.unpinned_binary"]
    );

    // A legacy Hub's unit runs `/opt/orbit-runtime/current/bin/nats-server`; the kernel names the release it resolves to.
    let mut legacy = inspection(&keys);
    legacy.exec_start = Some("/opt/orbit-runtime/current/bin/nats-server".into());
    legacy.exec_start_resolved = Some("/opt/orbit-runtime/2026.12.1/bin/nats-server".into());
    legacy.executable = legacy.exec_start_resolved.clone();
    assert_eq!(
        check_service(&legacy).status,
        Status::Passed,
        "{:?}",
        check_service(&legacy)
    );

    let mut unresolved = legacy.clone();
    unresolved.exec_start_resolved = None;
    assert_eq!(
        codes(&check_service(&unresolved)),
        vec!["service.executable_mismatch"]
    );

    let mut elsewhere = inspection(&keys);
    elsewhere.config_path = Some("/opt/nats.conf".into());
    assert_eq!(
        codes(&check_service(&elsewhere)),
        vec!["service.config_path"]
    );
}

#[test]
fn endpoint_needs_both_urls_on_one_authenticated_server() {
    let keys = keys();
    let i = inspection(&keys);
    let hub = Ok(endpoint("tls://broker.orbit:4222", "S1"));
    assert_eq!(
        check_endpoint(&hub, &Ok(endpoint("nats://10.8.0.5:4222", "S1")), &i).status,
        Status::Passed
    );
    let split = check_endpoint(&hub, &Ok(endpoint("nats://10.8.0.5:4222", "S2")), &i);
    assert_eq!(codes(&split), vec!["endpoint.split"]);

    let mut plain = endpoint("tls://broker.orbit:4222", "S1");
    plain.tls_required = false;
    plain.auth_required = false;
    let check = check_endpoint(&Ok(plain.clone()), &Ok(plain), &i);
    assert!(codes(&check).contains(&"endpoint.no_tls"), "{check:?}");
    assert!(
        codes(&check).contains(&"endpoint.unauthenticated"),
        "{check:?}"
    );

    let down = check_endpoint(&hub, &Err("connection refused".into()), &i);
    assert_eq!(codes(&down), vec!["endpoint.unreachable"]);

    let mut renamed = endpoint("nats://10.8.0.5:4222", "S1");
    renamed.server_name = "someone-else".into();
    let check = check_endpoint(&Ok(renamed.clone()), &Ok(renamed), &i);
    assert!(codes(&check).contains(&"endpoint.identity"), "{check:?}");
}

#[test]
fn config_checks_listeners_authorization_fingerprint_and_websocket_tls() {
    let keys = keys();
    let auth = keys.authorization();
    let expected = expected_listeners();
    let check = check_config(&inspection(&keys), &expected, &auth);
    assert_eq!(check.status, Status::Passed, "{check:?}");
    assert_eq!(
        check.facts["authorization_sha256"],
        check.facts["expected_authorization_sha256"]
    );

    let mut wildcard = inspection(&keys);
    wildcard.listeners = vec![
        "0.0.0.0:4222".parse().unwrap(),
        "[::]:4443".parse().unwrap(),
    ];
    assert_eq!(
        check_config(&wildcard, &expected, &auth).status,
        Status::Passed
    );

    let mut moved = inspection(&keys);
    moved.listeners = vec!["10.8.0.9:4222".parse().unwrap()];
    moved.foreign = vec!["10.8.0.5:4443".parse().unwrap()];
    assert_eq!(
        codes(&check_config(&moved, &expected, &auth)),
        vec![
            "config.client_listener",
            "config.websocket_listener",
            "config.foreign_listener"
        ]
    );

    let other = Keys::from_seed(&format!(
        "base64:{}",
        base64::engine::general_purpose::STANDARD.encode([9u8; 32])
    ))
    .unwrap();
    let mut foreign_auth = inspection(&keys);
    foreign_auth.users.push(other.legacy_user());
    assert_eq!(
        codes(&check_config(&foreign_auth, &expected, &auth)),
        vec!["config.authorization"],
        "an extra user changes the fingerprint"
    );
    assert_eq!(
        codes(&check_config(&inspection(&other), &expected, &auth)),
        vec!["config.authorization"]
    );

    // While the Hub's user rotates, the broker names exactly the users of the stored phase.
    use crate::db::nats_user::Phase;
    let at = |phase| self::keys().in_phase(phase);
    for (live, stored, passes) in [
        (Phase::Admitted, Phase::Active, true),
        (Phase::Legacy, Phase::Admitted, false),
        (Phase::Admitted, Phase::Retired, false),
        (Phase::Retired, Phase::Retired, true),
    ] {
        let check = check_config(
            &inspection(&at(live)),
            &expected,
            &at(stored).authorization(),
        );
        assert_eq!(
            check.status == Status::Passed,
            passes,
            "{live:?} {stored:?}"
        );
    }

    let mut no_tls = inspection(&keys);
    no_tls.websocket_certificate_sha256 = None;
    assert_eq!(
        codes(&check_config(&no_tls, &expected, &auth)),
        vec!["config.websocket_tls"]
    );
    let plain = ExpectedListeners::of("nats://10.8.0.5:4222", None).unwrap();
    assert_eq!(
        codes(&check_config(&inspection(&keys), &plain, &auth)),
        vec!["config.websocket_tls"],
        "a WebSocket listener the Hub does not expect"
    );
}

#[test]
fn jetstream_needs_the_role_store_and_persistent_streams() {
    let keys = keys();
    let i = inspection(&keys);
    let good = js(&[("ORDERS", Some("file")), ("RECEIPTS", Some("file"))]);
    assert_eq!(check_jetstream(&i, &good).status, Status::Passed);

    let check = check_jetstream(&i, &js(&[("ORDERS", Some("memory")), ("RECEIPTS", None)]));
    assert_eq!(
        codes(&check),
        vec!["jetstream.not_persistent", "jetstream.stream_missing"]
    );

    let mut moved = inspection(&keys);
    moved.jetstream = false;
    moved.store_dir = Some("/tmp/nats".into());
    moved.store_owner = Some("uid 0".into());
    assert_eq!(
        codes(&check_jetstream(
            &moved,
            &Err("JetStream not enabled".into())
        )),
        vec![
            "jetstream.disabled",
            "jetstream.store_dir",
            "jetstream.store_owner",
            "jetstream.unavailable"
        ]
    );
}

#[test]
fn a_failed_check_skips_the_rest_and_the_report_never_prints_secrets() {
    let seed = "base64:BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".to_owned();
    let hub_seed = keys().connect_seed();
    let check = Check::new(
        "owner",
        vec![fail(
            "owner.unreadable",
            format!(
                "leaked {seed} and {hub_seed} and -----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"
            ),
        )],
        BTreeMap::new(),
    );
    let report = Report::new(None, vec![check]);
    assert!(!report.passed);
    let names: Vec<&str> = report.checks.iter().map(|c| c.name).collect();
    assert_eq!(names, CHECKS);
    assert!(
        report.checks[1..]
            .iter()
            .all(|c| c.status == Status::Skipped)
    );

    let text = report.render(&[seed.clone(), hub_seed.clone()]);
    for secret in [seed.as_str(), hub_seed.as_str(), "PRIVATE KEY", "AAAA"] {
        assert!(!text.contains(secret), "{secret} printed: {text}");
    }
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["passed"], false);

    let all = Report::new(
        Some(NATS_NODE.into()),
        CHECKS
            .iter()
            .map(|n| Check::new(n, Vec::new(), BTreeMap::new()))
            .collect(),
    );
    assert!(all.passed);
    let stopped = Report::stopped(fail("probe.timed_out", "slow"));
    assert!(!stopped.passed);
    assert!(stopped.checks.iter().all(|c| c.status == Status::Skipped));
}

#[test]
fn an_unreadable_database_fails_before_any_connection() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = Inputs {
        db_path: dir.path().join("absent.db"),
        broker: external(),
        keys: keys(),
        subject_prefix: "orbit".into(),
        realtime_url: None,
        root_certificate: None,
    };
    let report = block_on(run(&inputs, &node_target()));
    assert!(!report.passed);
    assert_eq!(codes(&report.checks[0]), vec!["owner.unreadable"]);
    assert!(!dir.path().join("absent.db").exists());
}

fn adoption(node: &str, local: bool) -> Adoption {
    Adoption {
        node: node.into(),
        local,
        seal_key: (!local).then(|| format!("seal-{node}")),
    }
}

#[test]
fn adoption_owner_needs_no_other_nats_holder_and_a_readable_host() {
    assert!(check_adoption_owner(&fleet(&[]), &adoption(NATS_NODE, false)).passed());
    assert!(
        check_adoption_owner(&fleet(&[NATS_NODE]), &adoption(NATS_NODE, false)).passed(),
        "adopting the node's own placement again"
    );
    assert!(check_adoption_owner(&fleet(&[]), &adoption(HUB_NODE, true)).passed());
    let other = check_adoption_owner(&fleet(&["broker-2"]), &adoption(NATS_NODE, false));
    assert_eq!(codes(&other), vec!["owner.other_nats_holder"]);
    let mut unsealed = adoption(NATS_NODE, false);
    unsealed.seal_key = None;
    assert_eq!(
        codes(&check_adoption_owner(&fleet(&[]), &unsealed)),
        vec!["owner.not_checked_in"]
    );
}

#[test]
fn adopted_endpoint_must_be_the_inspected_process_with_a_server_name() {
    let keys = keys();
    let mut check = Check::new("endpoint", Vec::new(), BTreeMap::new());
    check_adopted_endpoint(&mut check, "nats://10.8.0.5:4222", &inspection(&keys));
    assert!(check.passed());

    let mut check = Check::new("endpoint", Vec::new(), BTreeMap::new());
    check_adopted_endpoint(&mut check, "nats://127.0.0.1:5222", &inspection(&keys));
    assert_eq!(codes(&check), vec!["endpoint.not_this_broker"]);
    assert_eq!(check.status, Status::Failed);

    let mut anonymous = inspection(&keys);
    anonymous.server_name = None;
    let mut check = Check::new("endpoint", Vec::new(), BTreeMap::new());
    check_adopted_endpoint(&mut check, "nats://10.8.0.5:4222", &anonymous);
    assert_eq!(codes(&check), vec!["endpoint.no_server_name"]);
}

#[test]
fn local_main_pid_reads_an_active_unit_only() {
    assert_eq!(local_main_pid("ActiveState=active\nMainPID=41\n"), Some(41));
    assert_eq!(local_main_pid("MainPID=41\nActiveState=active\n"), Some(41));
    assert_eq!(local_main_pid("ActiveState=inactive\nMainPID=0\n"), None);
    assert_eq!(local_main_pid("ActiveState=activating\nMainPID=41\n"), None);
    assert_eq!(local_main_pid("ActiveState=active\nMainPID=0\n"), None);
    assert_eq!(local_main_pid(""), None);
}

fn adoption_database(dir: &tempfile::TempDir, nats: &[&str]) -> std::path::PathBuf {
    let path = dir.path().join("orbit.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE nodes (id TEXT PRIMARY KEY, name TEXT, seal_key TEXT, version TEXT);
         CREATE TABLE node_roles (node TEXT, role TEXT, status TEXT, created_at TEXT);
         INSERT INTO nodes VALUES ('id-hub', 'hub', NULL, NULL), ('id-1', 'broker-1', 'seal-b', '1'),
             ('id-2', 'broker-2', NULL, NULL);",
    )
    .unwrap();
    for node in nats {
        conn.execute(
            "INSERT INTO node_roles VALUES ((SELECT id FROM nodes WHERE name = ?1), 'nats', 'failed', '')",
            [node],
        )
        .unwrap();
    }
    path
}

/// The serving Hub's broker is read in this process, never through an Orbit Agent, and only after the Hub's URL
/// admitted the Hub: an unreachable broker fails before the host is read.
#[test]
fn adoption_probe_reads_the_serving_hub_locally_and_stops_at_an_unreachable_broker() {
    let dir = tempfile::tempdir().unwrap();
    let path = adoption_database(&dir, &[]);
    let inputs = Inputs {
        db_path: path.clone(),
        broker: EffectiveBroker::from_env_values(Some("nats://127.0.0.1:1".into()), None),
        keys: keys(),
        subject_prefix: "orbit".into(),
        realtime_url: None,
        root_certificate: None,
    };
    let read: &LocalRead =
        &|_: &BrokerInspect| panic!("the host is read only after the endpoint admits the Hub");
    let report = block_on(run_adoption(&inputs, &adoption(HUB_NODE, true), Some(read)));
    assert!(!report.passed);
    assert_eq!(report.node.as_deref(), Some(HUB_NODE));
    assert!(report.checks[0].passed());
    assert_eq!(codes(&report.checks[1]), vec!["service.unreachable"]);
    assert!(
        report.checks[2..]
            .iter()
            .all(|c| c.status == Status::Skipped)
    );

    let held_dir = tempfile::tempdir().unwrap();
    let held = adoption_database(&held_dir, &["broker-2"]);
    let inputs = Inputs {
        db_path: held,
        ..inputs
    };
    let report = block_on(run_adoption(&inputs, &adoption(HUB_NODE, true), Some(read)));
    assert_eq!(
        codes(&report.checks[0]),
        vec!["owner.other_nats_holder"],
        "a failed nats row elsewhere blocks adoption"
    );

    let report = block_on(run_adoption(&inputs, &adoption(HUB_NODE, true), None));
    assert!(!report.passed);
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// The probe must stay off the paths that write: the bus setup, node consumers, and the config renderer (which
/// migrates the database and replaces the WSS PEM).
#[test]
fn the_probe_never_reaches_the_writing_paths() {
    let source = include_str!("broker_probe.rs");
    let code = source.split("#[cfg(test)]").next().unwrap();
    for forbidden in [
        concat!("Bus", "::"),
        concat!(".set", "up("),
        concat!("ensure", "_node"),
        concat!("from", "_env("),
        concat!("nats", "_config::"),
        concat!("mig", "rate"),
        concat!("get_or_", "create"),
        concat!("create_", "stream"),
        concat!("publish", "("),
        concat!("db::broker::", "put"),
        concat!("INS", "ERT"),
        concat!("UPD", "ATE"),
        concat!("DEL", "ETE"),
    ] {
        assert!(
            !code.contains(forbidden),
            "broker_probe.rs uses {forbidden}"
        );
    }
}
