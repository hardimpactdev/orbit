use orbit_firewall::nft::Element;

use super::super::tests::{TestKernel, only, rule, settings, snapshot, test_ports};
use super::*;

/// A default-drop node on revision 1, whose operator denies SSH.
fn node<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    let host = kernel.host(roles);
    host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
    let deny = rule(1, orbit_proto::firewall::Verdict::Deny, "22");
    host.apply_snapshot(&only(snapshot(1, vec![deny], Vec::new())))
        .unwrap();
    host
}

fn enforce() -> io::Result<PolicyMode> {
    Ok(PolicyMode::Enforce)
}

/// The keys of the opening the table was last loaded with, and the most time any has left.
fn open(kernel: &TestKernel) -> (Vec<Vec<u8>>, u64) {
    let elements: Vec<Element> = kernel
        .ruleset()
        .elements
        .into_iter()
        .map(|(_, element)| element)
        .collect();
    let left = elements.iter().filter_map(|e| e.expires_ms).max();
    (
        elements.into_iter().map(|e| e.key).collect(),
        left.unwrap_or(0),
    )
}

/// Moves the recorded opening into the past, as if this much time had gone by.
fn passes(roles: &roles::Settings, time: TimeDelta) {
    let path = path(&roles.state);
    let mut record: Record = read_json(&path).unwrap().unwrap();
    record.opened_at -= time;
    record.until -= time;
    write_json(&path, &record).unwrap();
}

#[test]
fn an_opening_covers_the_ports_sshd_listens_on_and_shows_in_the_nodes_state() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &roles);
    let confirmed = kernel.ruleset();
    // sshd moved, and no Hub confirmed the table that follows it.
    fs::create_dir_all(&host.etc_ssh).unwrap();
    let config = "ListenAddress 0.0.0.0:2222\nListenAddress [::]:2222\n";
    fs::write(host.etc_ssh.join("sshd_config"), config).unwrap();
    let state = || host.observe(enforce).unwrap().unwrap();
    assert_eq!(state().emergency_open, None);

    let record = host.emergency_open(60, enforce).unwrap();
    assert!(
        record.text().contains("SSH (TCP 22, 2222)"),
        "{}",
        record.text()
    );
    let (keys, left) = open(&kernel);
    let mut interface = b"orbit".to_vec();
    interface.resize(16, 0);
    assert_eq!(keys, [vec![0, 22], 2222u16.to_be_bytes().into(), interface]);
    assert!((3_590_000..=3_600_000).contains(&left), "{left}");
    // The policy itself is still the confirmed one.
    assert_eq!(
        orbit_firewall::nft::Ruleset {
            elements: Vec::new(),
            ..kernel.ruleset()
        },
        confirmed
    );
    let shown = state();
    assert_eq!(shown.in_sync, Some(true));
    assert_eq!(
        shown.emergency_open,
        Some(EmergencyOpen {
            until: Some(record.until)
        })
    );
    assert!(emergency_open(&roles));
}

#[test]
fn an_opening_keeps_its_remaining_time_over_a_restart_and_a_table_change() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &roles);
    host.emergency_open(60, enforce).unwrap();
    let minutes = |left: u64| left.div_ceil(60_000);
    assert_eq!(minutes(open(&kernel).1), 60);

    // A restart finds the table as it is, and the kernel counts on.
    let replaced = kernel.replaces.get();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(kernel.replaces.get(), replaced);
    // A changed table, a reverted one and a reboot load it again with what is left.
    passes(&roles, TimeDelta::minutes(20));
    host.apply_snapshot(&only(snapshot(2, Vec::new(), Vec::new())))
        .unwrap();
    assert_eq!(minutes(open(&kernel).1), 40);
    passes(&roles, TimeDelta::minutes(20));
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(minutes(open(&kernel).1), 20);
    // Its time ended while the node was off. A clock behind the opening cannot tell, and opens nothing.
    for time in [20, -90] {
        passes(&roles, TimeDelta::minutes(time));
        kernel.reboot();
        host.restore(|| panic!("the mode is known")).unwrap();
        assert_eq!(open(&kernel).0, Vec::<Vec<u8>>::new(), "{time}");
        assert!(!emergency_open(&roles));
    }
}

#[test]
fn emergency_close_ends_it_and_a_repeat_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &roles);
    let confirmed = kernel.ruleset();
    host.emergency_open(5, enforce).unwrap();
    assert!(host.emergency_close().unwrap());
    assert_eq!(kernel.ruleset(), confirmed);
    assert_eq!(host.observe(enforce).unwrap().unwrap().emergency_open, None);
    let replaced = kernel.replaces.get();
    assert!(!host.emergency_close().unwrap());
    assert_eq!(kernel.replaces.get(), replaced);
    // Nor does the next start open it again.
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(kernel.ruleset(), confirmed);
}

#[test]
fn a_failed_opening_leaves_nothing_open_that_was_not_open_before() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &roles);
    let reboot = || {
        kernel.reboot();
        host.restore(|| panic!("the mode is known")).unwrap();
        open(&kernel).0.len()
    };
    // The kernel refuses the table, or takes it and cannot be read back.
    for fail in [&kernel.fail_replace, &kernel.fail_read] {
        fail.set(true);
        assert!(host.emergency_open(5, enforce).is_err());
        assert_eq!(open(&kernel).0.len(), 0);
        fail.set(false);
        assert_eq!(reboot(), 0);
    }
    // A failed repeat leaves the opening that was active, with its own time.
    let first = host.emergency_open(5, enforce).unwrap();
    kernel.fail_read.set(true);
    assert!(host.emergency_open(240, enforce).is_err());
    kernel.fail_read.set(false);
    assert!(open(&kernel).1 <= 300_000);
    assert_eq!(host.emergency().unwrap(), Some(first));
    assert_eq!(reboot(), 2);
}

#[test]
fn a_shared_host_refuses_with_the_ufw_command_to_use() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = kernel.host(&roles);
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let refused = |probe: fn() -> io::Result<PolicyMode>| {
        let error = host.emergency_open(60, probe).unwrap_err();
        assert!(
            error.starts_with("firewall.emergency_unavailable: UFW decides on this node"),
            "{error}"
        );
        for command in [
            "ufw prepend allow proto tcp to any port 22\n",
            "ufw prepend allow in on orbit\n",
        ] {
            assert!(error.contains(command), "{error}");
        }
        assert!(!path(&roles.state).exists());
    };
    refused(|| Ok(PolicyMode::Coexist));
    // The table still follows UFW after someone switched it off, and the other way round.
    refused(enforce);
    kernel.configure(&roles, Some(test_ports())).unwrap();
    host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::Whole)
        .unwrap();
    refused(|| Ok(PolicyMode::Coexist));
    host.emergency_open(60, enforce).unwrap();
}
