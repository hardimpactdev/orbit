use std::sync::Mutex;

use super::super::confirm::tests::{deny, enforced};
use super::super::grants::{End, Tuple};
use super::super::strict_tests::{node, with_access};
use super::super::tests::{Shared, TestKernel, lan, only, settings, snapshot};
use super::*;
use orbit_proto::firewall::ClusterLanProtocol;

fn enforce() -> io::Result<PolicyMode> {
    Ok(PolicyMode::Enforce)
}

/// The node of `kernel` before its network starts: no interface has an address, and nobody answers.
fn early<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    HostFirewall {
        zones: |_| panic!("the zones are saved"),
        holder: |_| Ok(None),
        sync_ufw_cluster_lan: |_, _, _, _| panic!("ufw is not asked"),
        to_hub: &|| panic!("there is no Hub"),
        confirm: &|_, _| panic!("there is no Hub"),
        systemd: Some(Systemd {
            units: "/nonexistent".into(),
            systemctl: &|_| panic!("the unit does not change itself"),
        }),
        ..kernel.host(roles)
    }
}

/// Every file under `folder`, but for the lock that a change takes.
fn files(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else if !path.ends_with("firewall/lock") {
            out.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    out
}

#[test]
fn restore_command_loads_the_confirmed_policy_without_hub_network_or_docker() {
    for access in [Access::Legacy, Access::Strict] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = node(&kernel, &roles, &["ingress"]);
        host.apply_snapshot(&only(with_access(1, access))).unwrap();
        let confirmed = kernel.ruleset();
        // What the node says by now is no part of what it confirmed.
        fs::write(Path::new(&roles.role_marks()).join("dns"), "installed").unwrap();
        fs::create_dir_all(&host.etc_ssh).unwrap();
        fs::write(host.etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
        let saved = files(dir.path());

        kernel.reboot();
        assert_eq!(early(&kernel, &roles).restore_saved(), Ok(true));
        assert_eq!(kernel.ruleset(), confirmed, "{access:?}");
        // Only the table it was asked for.
        assert!(kernel.observation.borrow().is_none());
        assert_eq!(files(dir.path()), saved, "{access:?}");

        // Neither a repeat nor the agent finds anything to change.
        let replaces = kernel.replaces.get();
        assert_eq!(early(&kernel, &roles).restore_saved(), Ok(false));
        assert_eq!(host.restore(|| panic!("the mode is known")), Ok(false));
        assert_eq!(kernel.replaces.get(), replaces);
        assert_eq!(kernel.ruleset(), confirmed, "{access:?}");
    }
}

/// The table takes the grants along that the agent would: not those of a relay, whose socket ended, and one for an address
/// that is not up yet once it is.
#[test]
fn restore_command_takes_the_grants_over_as_the_agent_does() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let [stays, relay] = [101, 102].map(|last| Tuple {
        source: [192, 168, 6, last].into(),
        destination: [192, 168, 6, 10].into(),
        port: NonZeroU16::new(4460).unwrap(),
    });
    host.grant("split-svc:7:a:ssr", &[stays], End::Settled)
        .unwrap();
    let hour = End::Until(Utc::now() + chrono::TimeDelta::hours(1));
    host.grant("replica:x", &[relay], hour).unwrap();
    assert_eq!(kernel.grants().len(), 2);

    kernel.reboot();
    let with_address = HostFirewall {
        holder: host.holder,
        ..early(&kernel, &roles)
    };
    assert_eq!(with_address.restore_saved(), Ok(true));
    assert_eq!(kernel.grants(), [(stays, None)]);

    kernel.reboot();
    assert_eq!(early(&kernel, &roles).restore_saved(), Ok(true));
    assert_eq!(kernel.grants(), []);
    assert!(host.lacks_grants().unwrap());
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(kernel.grants(), [(stays, None)]);
}

#[test]
fn restore_command_never_loads_a_pending_candidate_as_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("the node loses power"));
    let host = enforced(&kernel, &roles);
    let confirmed = kernel.ruleset();
    let next = only(snapshot(2, vec![deny(2, "25")], Vec::new()));
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| host.apply_snapshot(&next)));
    assert!(cut.is_err());
    let candidate = kernel.ruleset();
    assert_ne!(candidate, confirmed);

    kernel.reboot();
    assert_eq!(early(&kernel, &roles).restore_saved(), Ok(true));
    assert_eq!(kernel.ruleset(), confirmed);
    // The agent still knows what was cut off, and settles it without another table.
    let waits = || host.look(None).unwrap().unwrap().unconfirmed;
    assert_eq!(waits(), Some(Unconfirmed::Waiting));
    let replaces = kernel.replaces.get();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!((waits(), kernel.replaces.get()), (None, replaces));
    assert_eq!(kernel.applied(&roles).unwrap().revision, 1);
}

#[test]
fn restore_command_without_a_readable_confirmed_policy_fails_and_changes_nothing() {
    type Damage = fn(&Path);
    let cases: [(&str, Damage, &str); 5] = [
        (
            "nothing is saved",
            |state| {
                fs::remove_file(state.join("firewall.json")).unwrap();
                fs::remove_file(state.join("firewall/rules.json")).unwrap();
            },
            "holds no confirmed firewall",
        ),
        (
            "only the mode is saved",
            |state| fs::remove_file(state.join("firewall/rules.json")).unwrap(),
            "holds no confirmed firewall",
        ),
        (
            "a damaged file",
            |state| fs::write(state.join("firewall/rules.json"), "{\"mode\":").unwrap(),
            "rules.json: EOF",
        ),
        (
            "an unreadable file",
            |state| {
                fs::remove_file(state.join("firewall/rules.json")).unwrap();
                fs::create_dir(state.join("firewall/rules.json")).unwrap();
            },
            "rules.json: Is a directory",
        ),
        // An agent from before snapshots changed the rules. What they render as was never confirmed.
        (
            "other rules",
            |state| fs::write(state.join("firewall/rules.json"), r#"{"rules":[]}"#).unwrap(),
            "holds no confirmed firewall",
        ),
    ];
    for (name, damage, why) in cases {
        for is_loaded in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let roles = settings(&dir);
            let kernel = TestKernel::default();
            enforced(&kernel, &roles);
            damage(dir.path());
            if !is_loaded {
                kernel.reboot();
            }
            let before = (kernel.table.borrow().clone(), kernel.replaces.get());
            let saved = files(dir.path());
            let error = early(&kernel, &roles).restore_saved().unwrap_err();
            assert!(error.starts_with("firewall.store_failed: "), "{error}");
            assert!(error.contains(why), "{name}: {error}");
            let after = (kernel.table.borrow().clone(), kernel.replaces.get());
            assert!(after == before, "{name}");
            assert_eq!(files(dir.path()), saved, "{name}");
        }
    }
}

/// A systemd that keeps its units in a folder. It runs none of them.
pub(in crate::executor::firewall) struct TestSystemd {
    pub(in crate::executor::firewall) units: tempfile::TempDir,
    /// The unit file it holds since the last reload.
    loaded: Shared<Option<String>>,
    pub(in crate::executor::firewall) enabled: Shared<bool>,
    /// What a failed run said.
    failed: Shared<Option<String>>,
    /// The command that fails.
    pub(in crate::executor::firewall) refuses: Shared<Option<&'static str>>,
    /// Every command but `show`.
    calls: Mutex<Vec<String>>,
}

impl TestSystemd {
    const UNIT: &str = "orbit-agent-firewall.service";

    pub(in crate::executor::firewall) fn new() -> Self {
        Self {
            units: tempfile::tempdir().unwrap(),
            loaded: Shared::default(),
            enabled: Shared::default(),
            failed: Shared::default(),
            refuses: Shared::default(),
            calls: Mutex::default(),
        }
    }

    fn file(&self) -> PathBuf {
        self.units.path().join(Self::UNIT)
    }

    pub(in crate::executor::firewall) fn on_disk(&self) -> Option<String> {
        fs::read_to_string(self.file()).ok()
    }

    pub(in crate::executor::firewall) fn run(&self, args: &[&str]) -> Result<String, String> {
        if self.refuses.get() == Some(args[0]) {
            return Err(format!("systemctl {}: refused", args[0]));
        }
        if args[0] != "show" {
            self.calls.lock().unwrap().push(args.join(" "));
        }
        assert!(args[0] == "daemon-reload" || args.last() == Some(&Self::UNIT));
        match args[0] {
            "show" => {
                let state = match (self.on_disk(), self.enabled.get()) {
                    (None, _) => "",
                    (_, true) => "enabled",
                    (_, false) => "disabled",
                };
                let is_outdated = self.on_disk() != *self.loaded.borrow();
                let failed = self.failed.borrow().clone();
                let (active, result) = match failed {
                    Some(_) => ("failed", "exit-code"),
                    None => ("inactive", "success"),
                };
                return Ok(format!(
                    "ActiveState={active}\nUnitFileState={state}\nNeedDaemonReload={}\nStatusText={}\nResult={result}\nExecMainStatus=1\n",
                    if is_outdated { "yes" } else { "no" },
                    failed.unwrap_or_default(),
                ));
            }
            "daemon-reload" => self.loaded.set(self.on_disk()),
            "enable" => self.enabled.set(true),
            "disable" => self.enabled.set(false),
            "reset-failed" => self.failed.set(None),
            other => panic!("systemctl {other}"),
        }
        Ok(String::new())
    }

    pub(in crate::executor::firewall) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

/// Starts the agent of `kernel` on a node with `systemd`, and answers what it reports about the unit.
fn start(
    kernel: &TestKernel,
    roles: &roles::Settings,
    systemd: &TestSystemd,
    mode: PolicyMode,
) -> Option<BootUnit> {
    let systemctl = |args: &[&str]| systemd.run(args);
    let host = HostFirewall {
        systemd: Some(Systemd {
            units: systemd.units.path().into(),
            systemctl: &systemctl,
        }),
        ..kernel.host(roles)
    };
    host.restore(|| Ok(mode)).unwrap();
    host.look(Some(mode)).unwrap().unwrap().boot
}

#[test]
fn an_existing_enforce_node_gets_the_boot_unit_once_from_its_agent() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    // An agent from before the unit set the node up.
    enforced(&kernel, &roles);
    let systemd = TestSystemd::new();
    let start = || start(&kernel, &roles, &systemd, PolicyMode::Enforce);
    assert_eq!(start(), Some(BootUnitState::Enabled.into()));
    let enable = format!("enable -- {}", TestSystemd::UNIT);
    // It is never started: the running node has its table.
    assert_eq!(systemd.calls(), ["daemon-reload", enable.as_str()]);

    let changed = || fs::metadata(systemd.file()).unwrap().modified().unwrap();
    let before = changed();
    assert_eq!(start(), Some(BootUnitState::Enabled.into()));
    assert_eq!((systemd.calls(), changed()), (Vec::new(), before));

    // Whatever an install was cut off after, or someone changed since, the next start puts right.
    let unit = render("orbit");
    for (file, loaded, enabled, calls) in [
        (None, None, false, &["daemon-reload", &enable][..]),
        (Some("[Unit]\n"), Some("[Unit]\n"), true, &["daemon-reload"]),
        (Some(&*unit), Some("[Unit]\n"), true, &["daemon-reload"]),
        (Some(&*unit), Some(&*unit), false, &[&*enable]),
    ] {
        match file {
            Some(text) => fs::write(systemd.file(), text).unwrap(),
            None => fs::remove_file(systemd.file()).unwrap(),
        }
        systemd.loaded.set(loaded.map(str::to_owned));
        systemd.enabled.set(enabled);
        assert_eq!(start(), Some(BootUnitState::Enabled.into()));
        assert_eq!(systemd.calls(), calls);
        assert_eq!(systemd.on_disk().as_ref(), Some(&unit));
    }
}

#[test]
fn the_boot_unit_runs_before_the_network_and_only_for_its_own_installation() {
    let text = render("orbit-alt");
    let lines: Vec<_> = text.lines().collect();
    for line in [
        "Before=network-pre.target shutdown.target",
        // Nothing else starts that target.
        "Wants=network-pre.target",
        // The default ones put it behind the targets that the network comes before.
        "DefaultDependencies=no",
        "Type=oneshot",
        "TimeoutStartSec=30",
        "EnvironmentFile=/etc/orbit-alt/agent.env",
        "ExecStart=/opt/orbit-alt-agent/current/bin/orbit-agent firewall restore",
        "WantsMountsFor=/etc/orbit-alt /opt/orbit-alt-agent /var/lib/orbit-alt",
    ] {
        assert!(lines.contains(&line), "{line}\n{text}");
    }
    // When it fails, nothing fails with it.
    for binding in ["Requires", "BindsTo", "OnFailure", "FailureAction"] {
        assert!(!text.contains(binding), "{text}");
    }
    assert_eq!(unit("orbit-alt"), "orbit-alt-agent-firewall.service");
    assert_ne!(file("orbit-alt"), file("orbit"));
}

#[test]
fn a_coexist_node_has_no_boot_unit_and_the_command_changes_nothing_there() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let systemd = TestSystemd::new();
    let start = |mode| start(&kernel, &roles, &systemd, mode);
    assert_eq!(start(PolicyMode::Coexist), None);
    assert_eq!((systemd.calls(), systemd.on_disk()), (Vec::new(), None));

    let host = kernel.host(&roles);
    let peers = vec![lan(20, ClusterLanProtocol::Tcp, 443)];
    host.apply_snapshot(&only(snapshot(1, Vec::new(), peers)))
        .unwrap();
    let saved = files(dir.path());
    kernel.reboot();
    assert_eq!(early(&kernel, &roles).restore_saved(), Ok(false));
    assert!(kernel.table.borrow().is_none());
    assert_eq!(files(dir.path()), saved);

    // One that enforced its firewall before has the unit no more, and leaves another installation's alone.
    fs::write(systemd.file(), render("orbit")).unwrap();
    let other = systemd.units.path().join(unit("orbit-alt"));
    fs::write(&other, render("orbit-alt")).unwrap();
    systemd.enabled.set(true);
    assert_eq!(start(PolicyMode::Coexist), None);
    assert_eq!((systemd.on_disk(), systemd.enabled.get()), (None, false));
    assert!(other.exists());
    systemd.calls();
    start(PolicyMode::Coexist);
    assert!(systemd.calls().is_empty());
}

/// The unit follows the mode when an operator's converge changes it, not only with the next start.
#[test]
fn the_boot_unit_follows_a_changed_mode() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    enforced(&kernel, &roles);
    let systemd = TestSystemd::new();
    let systemctl = |args: &[&str]| systemd.run(args);
    let host = HostFirewall {
        systemd: Some(Systemd {
            units: systemd.units.path().into(),
            systemctl: &systemctl,
        }),
        ..kernel.host(&roles)
    };
    for (mode, is_there) in [
        (PolicyMode::Enforce, true),
        (PolicyMode::Coexist, false),
        (PolicyMode::Enforce, true),
    ] {
        host.configure(&Sent::Nothing, Some(mode), Part::All)
            .unwrap();
        assert_eq!(systemd.on_disk().is_some(), is_there, "{mode:?}");
    }
}

#[test]
fn a_missing_disabled_or_failed_boot_unit_is_reported_and_does_not_stop_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    enforced(&kernel, &roles);
    let confirmed = kernel.ruleset();
    let systemd = TestSystemd::new();
    // `start` unwraps the agent's own restore.
    let start = |refuses| {
        systemd.refuses.set(refuses);
        kernel.reboot();
        let boot = start(&kernel, &roles, &systemd, PolicyMode::Enforce);
        assert_eq!(kernel.ruleset(), confirmed);
        boot.unwrap()
    };
    assert_eq!(start(Some("enable")), BootUnitState::Disabled.into());
    assert_eq!(start(Some("show")), BootUnitState::Unknown.into());
    fs::remove_file(systemd.file()).unwrap();
    // Something else holds its place, so it cannot be written.
    fs::create_dir(systemd.file()).unwrap();
    fs::write(systemd.file().join("other"), "").unwrap();
    assert_eq!(start(None).state, BootUnitState::Unknown);
    fs::remove_dir_all(systemd.file()).unwrap();
    assert_eq!(start(None), BootUnitState::Enabled.into());

    // The unit failed at this boot: with what the command said, or with nothing but its end.
    for (said, reported) in [
        (
            "firewall.store_failed: synthetic",
            "firewall.store_failed: synthetic",
        ),
        ("", "systemd: exit-code, exit status 1"),
    ] {
        systemd.failed.set(Some(said.into()));
        let failed = BootUnit {
            state: BootUnitState::Enabled,
            failure: Some(reported.into()),
        };
        assert_eq!(start(None), failed);
    }

    // Between two starts the node reports what someone did to the unit.
    let systemctl = |args: &[&str]| systemd.run(args);
    let host = HostFirewall {
        systemd: Some(Systemd {
            units: systemd.units.path().into(),
            systemctl: &systemctl,
        }),
        ..kernel.host(&roles)
    };
    systemd.failed.set(None);
    let look = || {
        let state = host.observe(enforce).unwrap().unwrap();
        assert!(!state.needs_reconcile() && !state.repairs_itself());
        state.boot.unwrap().state
    };
    systemd.enabled.set(false);
    assert_eq!(look(), BootUnitState::Disabled);
    fs::write(systemd.file(), "[Unit]\n").unwrap();
    assert_eq!(look(), BootUnitState::Missing);
    fs::remove_file(systemd.file()).unwrap();
    assert_eq!(look(), BootUnitState::Missing);
}

#[test]
fn a_failed_restore_tells_systemd_why_in_one_line_without_credentials() {
    let error = "firewall.store_failed: /var/lib/orbit/agent/firewall/rules.json:\n expected value";
    assert_eq!(reason(error), error.replace(":\n ", ": "));
    let leaked = reason("cannot read: password=synthetic-secret-1\nSTATUS=other");
    assert!(!leaked.contains("synthetic-secret-1") && !leaked.contains('\n'));
    assert_eq!(reason(&"é".repeat(REASON + 1)).chars().count(), REASON);

    // The settings that fail it hold a login, which none of their errors repeats.
    let root = tempfile::tempdir().unwrap();
    let (etc, state) = (root.path().join("etc"), root.path().join("state"));
    fs::create_dir_all(etc.join("orbit")).unwrap();
    fs::write(
        etc.join("orbit/agent.env"),
        "ORBIT_NATS_URL=nats://user:synthetic-secret-2@[damaged\nORBIT_INSTANCE_PROXY=http://user:synthetic-secret-2@192.0.2.1:3128\n",
    )
    .unwrap();
    let Err(error) = load_agent_settings(&etc, &state, |_| None) else {
        panic!("the address is damaged");
    };
    assert!(error.contains("ORBIT_NATS_URL"), "{error}");
    assert!(!error.contains("synthetic-secret-2"), "{error}");

    let socket = root.path().join("notify");
    let systemd = UnixDatagram::bind(&socket).unwrap();
    tell(&socket, "firewall.store_failed: synthetic").unwrap();
    let mut heard = [0; 128];
    let length = systemd.recv(&mut heard).unwrap();
    assert_eq!(&heard[..length], b"STATUS=firewall.store_failed: synthetic");
}
