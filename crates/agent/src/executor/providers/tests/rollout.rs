use super::*;
use orbit_proto::conn_server::{ConnServerIdentity, ConnServerPin, HostConnServerOutcome};
use std::os::unix::fs::symlink;

const OLD: &str = "4ca9442a01714ca9442a01714ca9442a01714ca9442a01714ca9442a01714ca9";
/// A folder name that is no release ID.
const UNKNOWN: &str = "0.7.7-unsupported-4ca9442a0171";
const IDLE: &[&str] = &["health", "env", "shell", "stopped", "shell", "logout"];
/// What the restarted server answers.
const READY: &[&str] = &["env", "health"];
/// What an observation asks, and an order for the release that already runs.
const RUNS: &[&str] = &["health"];

/// The files every release folder has beside its program.
fn release_files(dir: &Path) {
    for file in [
        "chrome.json",
        "sdk-host/index.mjs",
        "sdk-host/drivers/claude.mjs",
        "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
    ] {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}").unwrap();
    }
}

struct Unit {
    fixture: Fixture,
    pid: Cell<u32>,
    implicit: Cell<bool>,
    needs_reload: Cell<bool>,
    failure: Cell<&'static str>,
    startup: Cell<Duration>,
    /// What each look after a restart sees first, before the process as it is.
    early: Cell<&'static [&'static str]>,
    looks: RefCell<std::collections::VecDeque<&'static str>>,
    calls: RefCell<Vec<String>>,
    endpoints: RefCell<Vec<SocketAddrV4>>,
}

impl Unit {
    fn new() -> Self {
        let fixture = Fixture::new(false);
        let dir = fixture.dir.path();
        let root = dir.join("opt/conn-server");
        let old = root.join(OLD);
        fs::create_dir_all(&old).unwrap();
        fs::copy(dir.join("conn-server"), old.join("conn-server")).unwrap();
        release_files(&old);
        fs::write(old.join(".orbit-verified"), OLD).unwrap();
        symlink(&old, root.join("current")).unwrap();
        let instance = dir.join("runtime/conn-server");
        fs::create_dir_all(&instance).unwrap();
        symlink("separate", instance.join("current")).unwrap();
        let dropin = dir.join("system/conn-server.service.d");
        fs::create_dir_all(&dropin).unwrap();
        fs::write(
            dropin.join("99-orbit-provider.conf"),
            "[Service]\nEnvironmentFile=/fixture.env\n",
        )
        .unwrap();
        let mut descriptor = fixture.units.borrow()[0].clone();
        descriptor.program[0] = root.join("current/conn-server").display().to_string();
        descriptor.user = RunAs::Named(Some("fixture".into()));
        fs::write(
            &descriptor.source,
            "[Service]\nUser=fixture\nEnvironmentFile=/fixture.env\n",
        )
        .unwrap();
        fixture.units.replace(vec![descriptor]);
        let unit = Self {
            fixture,
            pid: Cell::new(1),
            implicit: Cell::new(false),
            needs_reload: Cell::new(false),
            failure: Cell::new(""),
            startup: Cell::new(Duration::ZERO),
            early: Cell::new(&[]),
            looks: Default::default(),
            calls: Default::default(),
            endpoints: Default::default(),
        };
        unit.start(false);
        unit
    }

    fn host(&self) -> Host<'_> {
        let mut host = self.fixture.host();
        host.manager = self;
        host.startup_timeout = self.startup.get();
        let kernel = std::sync::Arc::new(orbit_agent_vpn::fixture::FakeKernel::default());
        kernel.add_link("fixture", Some("wireguard"), &["192.0.2.10/24"]);
        host.vpn.kernel = kernel;
        host
    }

    fn root(&self) -> PathBuf {
        self.fixture.dir.path().join("opt/conn-server")
    }
    fn current(&self) -> PathBuf {
        self.root().join("current")
    }
    fn proc_dir(&self) -> PathBuf {
        self.fixture
            .dir
            .path()
            .join("proc")
            .join(self.pid.get().to_string())
    }

    /// Makes the running release the folder `id`, as an earlier install left it.
    fn runs(&self, id: &str) {
        fs::rename(self.root().join(OLD), self.root().join(id)).unwrap();
        fs::remove_file(self.current()).unwrap();
        symlink(id, self.current()).unwrap();
        self.start(false);
    }

    fn start(&self, wrong: bool) {
        // The process before is gone, so it no longer holds its release.
        let _ = fs::remove_dir_all(self.proc_dir());
        self.pid.set(self.pid.get() + 1);
        let dir = self.proc_dir();
        fs::create_dir_all(&dir).unwrap();
        let exe = if wrong {
            PathBuf::from("/bin/false")
        } else {
            self.current().join("conn-server").canonicalize().unwrap()
        };
        symlink(exe, dir.join("exe")).unwrap();
        let (args, socket) = if self.implicit.get() {
            ("", "socket:[102]")
        } else {
            ("--port\x003773\0", "socket:[101]")
        };
        fs::write(
            dir.join("cmdline"),
            format!("conn-server\0serve\0--host\x00192.0.2.10\0{args}"),
        )
        .unwrap();
        fs::create_dir(dir.join("net")).unwrap();
        fs::create_dir(dir.join("fd")).unwrap();
        // The namespace lists two listeners. Only one belongs to the unit,
        // including after its MainPID changes: 3774 when it chose the port.
        fs::write(
            dir.join("net/tcp"),
            concat!(
                "sl local_address rem_address st\n",
                "0: 0A0200C0:0EBD 00000000:0000 0A 0 0 0 0 0 101\n",
                "1: 0A0200C0:0EBE 00000000:0000 0A 0 0 0 0 0 102\n",
            ),
        )
        .unwrap();
        if self.failure.get() != "taken" {
            symlink(socket, dir.join("fd/4")).unwrap();
        }
        let runtime = self.host().root;
        let dropin = self.fixture.dir.path().join("system/conn-server.service.d");
        let environment = if dropin.join("orbit-provider.env").exists() {
            let config = fs::read_to_string(dropin.join("99-orbit-provider.conf")).unwrap();
            let unit = host::parse_systemd_unit(
                &dropin.join(SYSTEMD_UNIT),
                &format!("[Service]\nExecStart=/bin/true\n{config}"),
                None,
                &|path| fs::read_to_string(path).ok(),
            )
            .unwrap();
            unit.environment
                .into_iter()
                .map(|(key, value)| format!("{key}={value}\0"))
                .collect()
        } else {
            format!(
                "PATH={runtime}/bin:/bin\0SHELL={runtime}/conn-login\0ORBIT_CONN_SHELL=/bin/bash\0"
            )
        };
        fs::write(dir.join("environ"), environment).unwrap();
    }

    /// The running process as a look during its start may find it.
    fn starting(&self, service: &ConnServer, state: &str) -> Result<Option<Process>, Unready> {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join(self.pid.get().to_string());
        let mut account = service.conn_server.account.clone();
        if state != "gone" {
            fs::create_dir(&dir).unwrap();
            let exe = match state {
                "program" => PathBuf::from("/usr/lib/systemd/systemd-executor"),
                _ => fs::read_link(self.proc_dir().join("exe")).unwrap(),
            };
            symlink(exe, dir.join("exe")).unwrap();
            for file in ["cmdline", "environ"] {
                fs::copy(self.proc_dir().join(file), dir.join(file)).unwrap();
            }
        }
        match state {
            "owner" => account.uid += 1,
            "listener" => fs::write(
                dir.join("cmdline"),
                b"conn-server\0serve\0--port=4999\0--token=synthetic-private\0",
            )
            .unwrap(),
            "PATH" => fs::write(
                dir.join("environ"),
                b"PATH=/synthetic-private\0SHELL=/synthetic-private\0",
            )
            .unwrap(),
            _ => {}
        }
        let seen = ConnServer::scoped(
            HostConnServer {
                account,
                ..service.conn_server.clone()
            },
            RunAs::Named(None),
        );
        let started = self.fixture.process.borrow().started;
        read_process(&seen, self.pid.get(), started, scratch.path(), false).map(Some)
    }

    fn pin(&self, smoke: bool) -> ConnServerPin {
        let dir = self.fixture.dir.path();
        let source = dir.join("build");
        release_files(&source);
        let bin = source.join("conn-server");
        if smoke {
            fs::copy(dir.join("conn-server"), &bin).unwrap();
        } else {
            fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
        }
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let archive = dir.join("build.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(dir)
                .arg("build")
                .status()
                .unwrap()
                .success()
        );
        let sha256 = orbit_agent_tools::agent_install::runtime::sha256_file(&archive).unwrap();
        let bytes = fs::metadata(&archive).unwrap().len();
        fs::rename(archive, dir.join("cache").join(&sha256)).unwrap();
        ConnServerPin {
            identity: ConnServerIdentity {
                sha256,
                bytes,
                commit: "a".repeat(40),
            },
            url: "https://example.test/conn-server?signature=synthetic-private".into(),
        }
    }

    fn adopt(&self, pin: &ConnServerPin, steps: &[&str]) -> Result<(), &'static str> {
        self.fixture
            .serve(steps, || self.host().reconcile_conn_server(pin))
    }

    /// Leaves the running process with the environment it had before Orbit managed its CLIs.
    fn unmanaged(&self) {
        fs::write(
            self.proc_dir().join("environ"),
            b"PATH=/usr/bin:/bin\0SHELL=/bin/bash\0TOKEN=synthetic-private\0",
        )
        .unwrap();
    }

    fn refresh(&self, steps: &[&str]) -> Result<(), &'static str> {
        self.fixture.serve(steps, || {
            let host = self.host();
            let prepared = host
                .prepare(&mut roles::Run::default(), true, false, false)?
                .unwrap();
            host.finish(prepared)
        })
    }

    /// The result of `run` and what the agent logged meanwhile.
    fn logged<T>(&self, run: impl FnOnce() -> T) -> (T, String) {
        // With a single subscriber, tracing can cache a parallel test's lack of interest
        // in a warning. Keep both dispatches registered so it checks each thread.
        let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let log = self.fixture.dir.path().join("events");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(fs::File::create(&log).unwrap())
            .finish();
        let result = tracing::subscriber::with_default(subscriber, run);
        (result, fs::read_to_string(log).unwrap())
    }

    fn converge(&self, pin: Option<&ConnServerPin>, steps: &[&str]) -> Value {
        let mut ctx = ctx();
        ctx.roles.state = self.fixture.dir.path().join("state").display().to_string();
        self.fixture.serve(steps, || {
            converge_with_hooks(
                &self.host(),
                &ctx,
                &json!({"roles":[],"host_conn_server":pin.is_some(),"provider_cli":true,"conn_server":pin}),
                || Ok(()),
                |_, _| unreachable!(),
                |_, _| Ok(()),
                |_, _, _, _| unreachable!(),
                crate::observer::state::observe,
                |_, _, _, _| unreachable!(),
            )
            .unwrap()
        })
    }

    fn unchanged(&self) {
        assert_eq!(
            fs::read_link(self.current()).unwrap(),
            self.root().join(OLD)
        );
        assert_eq!(self.calls.borrow().len(), 0);
    }
}

impl Manager for Unit {
    fn local_listener(&self, at: SocketAddrV4) -> SocketAddrV4 {
        self.endpoints.borrow_mut().push(at);
        if self.failure.get() == "unreachable" {
            return SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        }
        let expected = if self.implicit.get() {
            "192.0.2.10:3774"
        } else {
            "192.0.2.10:3773"
        };
        assert_eq!(at, expected.parse::<SocketAddrV4>().unwrap());
        SocketAddrV4::new(
            Ipv4Addr::LOCALHOST,
            self.fixture.listener.local_addr().unwrap().port(),
        )
    }

    fn process(&self, service: &ConnServer) -> Result<Option<Process>, Unready> {
        if service.conn_server.environment_id == "second" {
            assert!(service.user);
        }
        if self.fixture.dir.path().join("replaced").exists() {
            self.pid.set(999);
        }
        if self.pid.get() == 0 {
            return Ok(None);
        }
        let state = self.looks.borrow_mut().pop_front();
        if let Some(state) = state.filter(|state| *state != "ready") {
            return self.starting(service, state);
        }
        read_process(
            service,
            self.pid.get(),
            self.fixture.process.borrow().started,
            &self.fixture.dir.path().join("proc"),
            self.needs_reload.get(),
        )
        .map(Some)
    }

    fn control(&self, _: &ConnServer, args: &[&str]) -> Result<String, &'static str> {
        if args == ["daemon-reload"] {
            self.fixture.reloads.set(self.fixture.reloads.get() + 1);
            self.needs_reload.set(self.failure.get() == "reload");
            if self.needs_reload.get() {
                return Err(UNAVAILABLE);
            }
            return Ok(String::new());
        }
        assert_eq!(args[1], SYSTEMD_UNIT);
        self.calls.borrow_mut().push(args[0].to_owned());
        self.looks
            .replace(self.early.get().iter().copied().collect());
        match (args[0], self.failure.get()) {
            ("try-restart", "restart" | "rollback") => {
                self.pid.set(0);
                return Err(UNAVAILABLE);
            }
            ("try-restart", "startup") => self.pid.set(0),
            ("try-restart", "wrong") => self.start(true),
            ("try-restart", "same") => {}
            ("try-restart", _) => self.start(false),
            ("restart", "rollback") => return Err(UNAVAILABLE),
            ("restart", _) => {
                assert_eq!(
                    fs::read_link(self.current()).unwrap(),
                    self.root().join(OLD)
                );
                self.pid.set(self.pid.get().max(20));
                self.start(false);
            }
            _ => panic!("unexpected service control"),
        }
        Ok(String::new())
    }
}

#[test]
fn host_conn_server_cutover_verified_idle_swap_and_quiet_repeat() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    let stale = "e".repeat(64);
    runtime::conn_server::install_standalone(
        &unit.host().opt,
        &stale,
        &Path::new(&unit.host().cache).join(&pin.identity.sha256),
    )
    .unwrap();
    let before = unit
        .fixture
        .serve(RUNS, || unit.host().observe_conn_server().unwrap());
    assert_eq!(before.active.as_deref(), Some(OLD));
    assert!(before.healthy);
    assert_eq!(unit.adopt(&pin, &[IDLE, READY].concat()), Ok(()));
    assert_eq!(
        fs::read_link(unit.current()).unwrap(),
        Path::new(&pin.identity.sha256)
    );
    assert!(unit.root().join(OLD).join("conn-server").exists());
    assert!(!unit.root().join(stale).exists());
    let dir = unit.fixture.dir.path();
    assert_eq!(
        fs::read_link(dir.join("runtime/conn-server/current")).unwrap(),
        Path::new("separate")
    );
    assert_eq!(
        fs::read_to_string(dir.join(SYSTEMD_UNIT)).unwrap(),
        "[Service]\nUser=fixture\nEnvironmentFile=/fixture.env\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("system/conn-server.service.d/99-orbit-provider.conf"))
            .unwrap(),
        "[Service]\nEnvironmentFile=/fixture.env\n"
    );
    assert_eq!(unit.adopt(&pin, RUNS), Ok(()));
    assert_eq!(*unit.calls.borrow(), ["try-restart"]);
    let after = unit
        .fixture
        .serve(RUNS, || unit.host().observe_conn_server().unwrap());
    assert_eq!(after.active, Some(pin.identity.sha256));
    assert!(after.healthy && after.outcome == HostConnServerOutcome::Ready);
}

#[test]
fn host_conn_server_release_ids_select_only_current_names() {
    for id in ["a".repeat(40).as_str(), "0.7.7", "0.7.7-rc.1"] {
        let unit = Unit::new();
        let pin = unit.pin(true);
        unit.runs(id);
        let report = unit
            .fixture
            .serve(RUNS, || unit.host().observe_conn_server().unwrap());
        assert_eq!(report.active.as_deref(), Some(id));
        assert_eq!(unit.adopt(&pin, &[IDLE, READY].concat()), Ok(()), "{id}");
        assert!(unit.root().join(id).join("conn-server").exists());
    }

    // No part of an unknown name selects a release. Nothing is asked, staged, restarted or removed.
    for id in [
        UNKNOWN,
        "unsupported",
        "0.7.7-unsupported-4ca9442a01714ca9442a01714ca9442a01714ca9",
        &OLD[..63],
        &OLD.to_uppercase(),
    ] {
        let unit = Unit::new();
        let pin = unit.pin(true);
        unit.runs(id);
        for _ in 0..2 {
            assert_eq!(unit.adopt(&pin, &[]), Err(UNAVAILABLE), "{id}");
            let report = unit
                .fixture
                .serve(&[], || unit.host().observe_conn_server().unwrap());
            assert_eq!(report.active, None, "{id}");
            assert!(!report.healthy);
        }
        assert_eq!(fs::read_link(unit.current()).unwrap(), Path::new(id));
        assert!(unit.root().join(id).join("conn-server").exists());
        assert!(!unit.root().join(&pin.identity.sha256).exists());
        assert!(unit.calls.borrow().is_empty());
    }
}

#[test]
fn host_conn_server_release_rollback_and_unknown_folders_survive_repeated_rollouts() {
    let unit = Unit::new();
    let root = unit.root();
    // Complete and marked like a release, so only its name keeps it.
    let unknown = root.join(UNKNOWN);
    fs::create_dir(&unknown).unwrap();
    fs::copy(
        root.join(OLD).join("conn-server"),
        unknown.join("conn-server"),
    )
    .unwrap();
    release_files(&unknown);
    fs::write(unknown.join(".orbit-verified"), UNKNOWN).unwrap();
    let has = |id: &str| root.join(id).join("conn-server").exists();

    let first = unit.pin(true);
    unit.failure.set("health");
    let steps = [IDLE, &["env", "unhealthy"], READY].concat();
    assert_eq!(
        unit.adopt(&first, &steps),
        Err("conn.host_conn_server_health_failed")
    );
    assert_eq!(fs::read_link(unit.current()).unwrap(), root.join(OLD));
    assert!(has(OLD) && has(UNKNOWN));

    unit.failure.set("");
    assert_eq!(unit.adopt(&first, &[IDLE, READY].concat()), Ok(()));
    assert!(has(OLD) && has(UNKNOWN));
    // The same order again changes nothing, so the release to roll back to stays.
    assert_eq!(unit.adopt(&first, RUNS), Ok(()));
    assert!(has(OLD) && has(UNKNOWN));

    fs::write(unit.fixture.dir.path().join("build/second"), "").unwrap();
    let second = unit.pin(true);
    assert_ne!(first.identity.sha256, second.identity.sha256);
    assert_eq!(unit.adopt(&second, &[IDLE, READY].concat()), Ok(()));
    assert_eq!(
        fs::read_link(unit.current()).unwrap(),
        Path::new(&second.identity.sha256)
    );
    // Now the first is the one to roll back to, and the one before it goes.
    assert!(has(&first.identity.sha256) && has(UNKNOWN));
    assert!(!root.join(OLD).exists());
}

#[test]
fn host_conn_server_cutover_rejects_bad_smoke_without_exposing_the_download_url() {
    let unit = Unit::new();
    let pin = unit.pin(false);
    assert_eq!(
        unit.adopt(&pin, &[]),
        Err("conn.host_conn_server_stage_failed")
    );
    assert!(!unit.root().join(pin.identity.sha256).exists());
    unit.unchanged();
}

#[test]
fn host_conn_server_cutover_restores_exact_link_and_reverifies_even_a_failed_unit() {
    for (failure, code) in [
        ("restart", "conn.host_conn_server_restart_failed"),
        ("startup", "conn.host_conn_server_restart_failed"),
        ("wrong", "conn.host_conn_server_identity_failed"),
        ("same", "conn.host_conn_server_identity_failed"),
        ("health", "conn.host_conn_server_health_failed"),
        ("foreign", "conn.host_conn_server_health_failed"),
        ("rollback", "conn.host_conn_server_rollback_failed"),
    ] {
        let unit = Unit::new();
        unit.failure.set(failure);
        let pin = unit.pin(true);
        let mut steps = IDLE.to_vec();
        match failure {
            "health" => steps.extend(["env", "unhealthy"]),
            "foreign" => steps.push("foreign"),
            _ => {}
        }
        if failure != "rollback" {
            steps.extend(READY);
        }
        assert_eq!(unit.adopt(&pin, &steps), Err(code));
        assert_eq!(*unit.calls.borrow(), ["try-restart", "restart"]);
        assert_eq!(
            fs::read_link(unit.current()).unwrap(),
            unit.root().join(OLD)
        );
        if failure != "rollback" {
            let report = unit
                .fixture
                .serve(RUNS, || unit.host().observe_conn_server().unwrap());
            assert_eq!(report.active.as_deref(), Some(OLD));
            assert!(report.healthy && report.outcome == HostConnServerOutcome::Failed);
        }
    }
}

/// What systemd shows between the end of `systemctl` and the start of the service program.
const STARTING: &[&str] = &["program", "owner", "gone"];

#[test]
fn host_conn_server_start_waits_for_the_new_process_on_upgrade_and_rollback() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    unit.startup.set(Duration::from_secs(30));
    unit.early.set(STARTING);
    // The unit fails at once, so only the previous version is waited for.
    unit.failure.set("restart");
    assert_eq!(unit.adopt(&pin, &[IDLE, READY].concat()), Err(RESTART));
    assert_eq!(*unit.calls.borrow(), ["try-restart", "restart"]);
    assert!(unit.looks.borrow().is_empty());
    assert_eq!(
        fs::read_link(unit.current()).unwrap(),
        unit.root().join(OLD)
    );

    // The new version is also not ready while it answers unhealthy, and no answer
    // counts when the process changed meanwhile.
    unit.failure.set("");
    unit.early
        .set(&["program", "owner", "gone", "ready", "ready", "program"]);
    let steps = [IDLE, &["env", "unhealthy"], READY, READY].concat();
    assert_eq!(unit.adopt(&pin, &steps), Ok(()));
    assert_eq!(unit.calls.borrow().len(), 3);
    assert_eq!(unit.adopt(&pin, RUNS), Ok(()));
    assert_eq!(unit.calls.borrow().len(), 3);
}

#[test]
fn host_conn_server_start_rolls_back_a_wrong_program_only_after_the_timeout() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    let timeout = Duration::from_millis(400);
    unit.startup.set(timeout);
    unit.failure.set("wrong");
    let begun = Instant::now();
    assert_eq!(unit.adopt(&pin, &[IDLE, READY].concat()), Err(IDENTITY));
    assert!(begun.elapsed() >= timeout);
    assert_eq!(*unit.calls.borrow(), ["try-restart", "restart"]);
}

#[test]
fn host_conn_server_start_never_asks_another_owner_of_the_port() {
    // The listener would answer as the right, healthy server. Only the socket
    // is missing from the new process, so no request may follow the idle check.
    for implicit in [true, false] {
        let unit = Unit::new();
        unit.implicit.set(implicit);
        unit.start(false);
        let pin = unit.pin(true);
        unit.failure.set("taken");
        let (result, events) = unit.logged(|| unit.adopt(&pin, IDLE));
        assert_eq!(result, Err("conn.host_conn_server_rollback_failed"));
        assert_eq!(*unit.calls.borrow(), ["try-restart", "restart"]);
        let check = if implicit { "port" } else { "port owner" };
        assert_eq!(events.matches(&format!("check=\"{check}\"")).count(), 2);

        // The provider switch gives its session to no other listener either.
        let unit = Unit::new();
        unit.implicit.set(implicit);
        unit.start(false);
        unit.unmanaged();
        unit.failure.set("taken");
        let (result, events) = unit.logged(|| unit.refresh(&ADOPT[..5]));
        assert_eq!(result, Err(PENDING));
        assert!(unit.host().pending.exists());
        let line = format!("step=\"provider refresh\" check=\"{check}\"");
        assert_eq!(events.matches(&line).count(), 1);
    }
}

#[test]
fn host_conn_server_start_port_owner_reads_both_socket_tables() {
    let dir = tempfile::tempdir().unwrap();
    for folder in ["fd", "net"] {
        fs::create_dir(dir.path().join(folder)).unwrap();
    }
    symlink("socket:[7]", dir.path().join("fd/3")).unwrap();
    let owns = |v4: &[&str], v6: &[&str]| {
        for (file, rows) in [("net/tcp", v4), ("net/tcp6", v6)] {
            let rows: String = rows
                .iter()
                .map(|row| {
                    let (at, inode) = row.split_once(' ').unwrap();
                    format!("0: {at} 0:0 0A 0 0 0 0 0 {inode}\n")
                })
                .collect();
            fs::write(dir.path().join(file), format!("header\n{rows}")).unwrap();
        }
        owns_port(dir.path(), "192.0.2.10:3773".parse().unwrap()).unwrap()
    };
    let any = format!("{}:0EBD", "0".repeat(32));
    let mapped = "0000000000000000FFFF00000A0200C0:0EBD";
    // A socket on the address, on every address, or handed over by systemd.
    assert!(owns(&["0A0200C0:0EBD 7"], &[]));
    assert!(owns(&["00000000:0EBD 7"], &[]));
    assert!(owns(&[], &[&format!("{any} 7")]));
    assert!(owns(&[], &[&format!("{mapped} 7")]));
    // Another service may take the same port for IPv6 only.
    assert!(owns(&["0A0200C0:0EBD 7"], &[&format!("{any} 8")]));
    // Another owner, another port or address, or an unclear owner.
    assert!(!owns(&["0A0200C0:0EBD 8"], &[]));
    assert!(!owns(&["0A0200C0:0EBE 7", "0100007F:0EBD 7"], &[]));
    assert!(!owns(&["0A0200C0:0EBD 8"], &[&format!("{any} 7")]));
    assert!(!owns(&[], &[&format!("{any} 8")]));
    fs::remove_file(dir.path().join("net/tcp6")).unwrap();
    assert_eq!(
        owns_port(dir.path(), "192.0.2.10:3773".parse().unwrap()),
        Ok(false)
    );
}

#[test]
fn host_conn_server_start_rejected_provider_restart_logs_the_step_and_stays_pending() {
    let unit = Unit::new();
    unit.unmanaged();
    unit.failure.set("restart");
    let (result, events) = unit.logged(|| unit.refresh(&ADOPT[..5]));
    assert_eq!(result, Err(UNAVAILABLE));
    assert!(unit.host().pending.exists());
    assert_eq!(*unit.calls.borrow(), ["try-restart"]);
    assert_eq!(events.matches("WARN").count(), 1);
    assert!(events.contains("step=\"provider refresh\" check=\"systemctl try-restart\""));
    assert!(!events.contains("synthetic-private"));
}

#[test]
fn host_conn_server_start_provider_switch_waits_and_keeps_the_marker_on_failure() {
    let unit = Unit::new();
    unit.unmanaged();
    unit.early.set(&["PATH"]);
    assert_eq!(unit.refresh(&ADOPT[..5]), Err(PENDING));
    assert!(unit.host().pending.exists());

    unit.unmanaged();
    unit.startup.set(Duration::from_secs(30));
    unit.early.set(STARTING);
    unit.refresh(ADOPT).unwrap();
    assert!(unit.looks.borrow().is_empty());
    assert!(!unit.host().pending.exists());
    assert_eq!(*unit.calls.borrow(), ["try-restart", "try-restart"]);
}

#[test]
fn host_conn_server_start_failure_logs_the_check_without_any_value() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    for (early, check) in [
        (&["program"][..], "program"),
        (&["owner"], "owner"),
        (&["listener"], "listener"),
        (&["PATH"], "PATH"),
        (&["gone"], "process entry"),
    ] {
        unit.early.set(early);
        let (result, events) = unit.logged(|| unit.adopt(&pin, IDLE));
        assert_eq!(result, Err("conn.host_conn_server_rollback_failed"));
        for step in ["upgrade", "rollback"] {
            let line = format!("step=\"{step}\" check=\"{check}\"");
            assert_eq!(events.matches(&line).count(), 1, "{line}");
        }
        assert!(!events.contains("synthetic-private"));
    }
}

#[test]
fn host_conn_server_safety_logs_why_an_idle_check_proved_nothing() {
    let unit = Unit::new();
    unit.unmanaged();
    for (steps, problem, reason) in [
        (&["refused"][..], CHECK_FAILED, "conn.activity_unavailable"),
        (
            &["shell", "refused"],
            CHECK_FAILED,
            "conn.activity_unavailable",
        ),
        (
            &["shell", "unreadable"],
            CHECK_FAILED,
            "conn.activity_unavailable",
        ),
        (
            &["shell", "stopped", "archived"],
            INCONCLUSIVE,
            "the server's state changed during the check",
        ),
    ] {
        let steps = [&["env"], steps, &["logout"]].concat();
        let (result, events) = unit.logged(|| unit.refresh(&steps));
        assert_eq!(result, Err(problem), "{steps:?}");
        assert_eq!(events.matches("WARN").count(), 1, "{events}");
        let line = format!("code=\"{problem}\" reason=\"{reason}\"");
        assert!(events.contains(&line), "{events}");
        for private in ["synthetic-private", "/api/", "127.0.0.1"] {
            assert!(!events.contains(private), "{events}");
        }
    }
    // Busy means that work is running, and needs no reason.
    let (result, events) = unit.logged(|| unit.refresh(&["env", "active", "logout"]));
    assert_eq!((result, events.as_str()), (Err(BUSY), ""));
    unit.unchanged();
}

#[test]
fn host_conn_server_without_config_defers_busy_then_upgrades_before_provider_refresh() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    unit.unmanaged();
    let busy = unit.converge(Some(&pin), &["health", "old-env", "active", "logout"]);
    assert!(busy.to_string().contains(BUSY));
    unit.unchanged();
    assert!(unit.host().pending.exists());

    let idle = &["health", "old-env", "shell", "stopped", "shell", "logout"][..];
    let done = unit.converge(
        Some(&pin),
        &[idle, READY, &["env", "refresh", "logout"]].concat(),
    );
    assert!(done["provider_cli_problem"].is_null());
    assert!(!unit.host().pending.exists());
    assert_eq!(*unit.calls.borrow(), ["try-restart"]);
    assert_eq!(
        fs::read_link(unit.current()).unwrap(),
        Path::new(&pin.identity.sha256)
    );
}

#[test]
fn host_conn_server_rejects_failed_health_session_and_identity_without_logging_values() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    for (steps, reason) in [
        (&["unhealthy"][..], "health check failed"),
        (&["health", "wrong-session"], "session not authenticated"),
        (&["health", "old-foreign"], "environment ID mismatch"),
        (&["health", "refused", "logout"], "answered 403"),
    ] {
        let (result, events) = unit.logged(|| unit.adopt(&pin, steps));
        assert_eq!(result, Err(UNAVAILABLE));
        assert!(events.contains(reason), "{events}");
        for private in ["synthetic-private", "127.0.0.1", "another"] {
            assert!(!events.contains(private));
        }
        unit.unchanged();
    }
}

#[test]
fn host_conn_server_safety_defers_archived_invalid_busy_and_stale_then_retries() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    for (activity, problem) in [
        (&["archived", "running"][..], BUSY),
        (&["active"], BUSY),
        (&["invalid"], CHECK_FAILED),
        (&["refused"], CHECK_FAILED),
    ] {
        assert_eq!(
            unit.adopt(&pin, &[&["health", "env"], activity, &["logout"]].concat()),
            Err(problem)
        );
        unit.unchanged();
    }
    let report = unit
        .fixture
        .serve(RUNS, || unit.host().observe_conn_server().unwrap());
    assert_eq!(report.outcome, HostConnServerOutcome::Deferred);
    let pid = unit.pid.get();
    fs::write(unit.fixture.dir.path().join("replace"), "").unwrap();
    assert_eq!(unit.adopt(&pin, IDLE), Err(UNAVAILABLE));
    unit.unchanged();
    fs::remove_file(unit.fixture.dir.path().join("replaced")).unwrap();
    unit.pid.set(pid);
    assert_eq!(unit.adopt(&pin, &[IDLE, READY].concat()), Ok(()));
}

#[test]
fn host_conn_server_address_wireguard_only_both_paths_and_real_unavailable() {
    let unit = Unit::new();
    let host = unit.host();
    let service = discover(&unit.fixture).unwrap().unwrap();
    let process = host.process(&service).unwrap().unwrap();
    let listener = TcpListener::bind("127.0.0.2:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(conn_guest::environment(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).is_err());
    unit.fixture
        .serve(&["env", "refresh", "logout"], || {
            host.refresh(&service, &process)
        })
        .unwrap();
    let pin = unit.pin(true);
    unit.adopt(&pin, &[IDLE, READY].concat()).unwrap();
    assert!(unit.endpoints.borrow().len() >= 2);
    drop(listener);
    let unavailable = unit.fixture.host();
    unit.fixture.units.borrow_mut()[0].program[5] = port.to_string();
    let process = unavailable.process(&service).unwrap().unwrap();
    assert_eq!(unavailable.refresh(&service, &process), Err(UNAVAILABLE));
}

#[test]
fn host_conn_server_address_implicit_port_requires_a_unique_owned_socket() {
    let unit = Unit::new();
    unit.implicit.set(true);
    unit.start(false);
    let pin = unit.pin(true);
    let host = unit.host();
    let service = discover(&unit.fixture).unwrap().unwrap();
    let process = host.process(&service).unwrap().unwrap();
    let fd = unit.proc_dir().join("fd/5");
    symlink("socket:[101]", &fd).unwrap();
    assert_eq!(host.refresh(&service, &process), Err(UNAVAILABLE));
    assert_eq!(unit.adopt(&pin, &[]), Err(UNAVAILABLE));
    assert!(host.relay_prompt("fixture").is_err());
    unit.unchanged();
    assert!(unit.endpoints.borrow().is_empty());
    fs::remove_file(fd).unwrap();

    unit.fixture
        .serve(&["env", "refresh", "logout"], || {
            host.refresh(&service, &process)
        })
        .unwrap();
    assert!(host.relay_prompt("fixture").is_ok());
    unit.adopt(&pin, &[IDLE, READY].concat()).unwrap();
    assert_eq!(*unit.calls.borrow(), ["try-restart"]);
    assert!(unit.endpoints.borrow().len() >= 4);
    assert!(unit.endpoints.borrow().iter().all(|at| at.port() == 3774));
    fs::remove_file(unit.proc_dir().join("fd/4")).unwrap();
    assert!(host.relay_prompt("fixture").is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_conn_server_address_implicit_port_registers_then_replays_on_wireguard() {
    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use conn_guest::register::{self, Outcome};
    use orbit_agent::conn_relay::{AnnotationSessions, Relay, Session};
    use orbit_proto::rpc::ModelCatalogDeliver;

    struct NoGuests;
    impl AnnotationSessions for NoGuests {
        async fn annotation_session(&self, _: u64) -> Result<Session, String> {
            unreachable!("host delivery")
        }
    }

    let unit = Unit::new();
    unit.implicit.set(true);
    {
        let mut units = unit.fixture.units.borrow_mut();
        units[0].program.truncate(4);
        units[0].program[3] = "192.0.2.10".into();
    }
    unit.start(false);
    assert_eq!(host::discover(&unit.fixture).unwrap().unwrap().port, 3773);
    unit.adopt(&unit.pin(true), &[IDLE, READY].concat())
        .unwrap();

    // Route the synthetic WireGuard destination to an offline listener. The
    // Hub must still receive the actual URL and only one registration.
    let listener = unit.fixture.listener.try_clone().unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let (posts, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let registered = posts.clone();
    let router = Router::new()
        .route(conn_guest::ENVIRONMENT_PATH, get(|| async {
            Json(json!({"environmentId":"fixture","label":"Test Conn Server","serverVersion":"replacement"}))
        }))
        .route(register::REGISTER_PATH, post(move |Json(body): Json<Value>| async move {
            assert!(body["admin_session"] == "synthetic-private");
            assert_eq!(body["url"], "http://192.0.2.10:3774");
            assert_eq!(body["environment_id"], "fixture");
            registered.send("registration").unwrap();
            Json(json!({"data":{}}))
        }))
        .route("/api/orbit/model-catalog", post(move |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert!(headers["authorization"] == "Bearer synthetic-private");
            assert_eq!(body["environmentId"], "fixture");
            assert_eq!(body["revision"], 7);
            posts.send("catalog").unwrap();
            Json(json!({"revision":7,"applied":true}))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let wg = "192.0.2.10".parse().unwrap();
    let path = register::state_path(unit.fixture.dir.path());
    assert!(!path.exists());
    let hub = register::Hub::new(&base, None, None, register::HUB_TIMEOUT).unwrap();
    let mut registrar = register::Registrar::new(path, wg, hub);
    let source = |ip| unit.host().registration_conn_server(ip);
    let fetch = |at| conn_guest::environment(unit.local_listener(at));
    let now = chrono::Utc::now();
    let (result, _) = registrar
        .tick(&source, &HostConnServer::cli, &fetch, now)
        .await;
    let Outcome::Registered(saved) = result.unwrap() else {
        panic!("expected first registration")
    };
    assert_eq!(saved.url, "http://192.0.2.10:3774");
    assert_eq!(seen.try_recv().unwrap(), "registration");
    assert!(
        !fs::read_to_string(&registrar.state_path)
            .unwrap()
            .contains("synthetic-private")
    );

    let session = unit.host().relay_prompt(&saved.environment_id).unwrap();
    let call = ModelCatalogDeliver {
        instance_id: None,
        environment_id: saved.environment_id,
        catalog: serde_json::from_value(
            json!({"schema_version":1,"revision":7,"models":[],"families":[]}),
        )
        .unwrap(),
    };
    let relay = Relay::new(NoGuests, "/srv/workspace").unwrap();
    let ack = relay
        .model_catalog_deliver(call, move |_| Ok(session))
        .await
        .unwrap();
    assert_eq!(ack.revision, 7);
    assert_eq!(seen.try_recv().unwrap(), "catalog");
    let (result, _) = registrar
        .tick(&source, &HostConnServer::cli, &fetch, now)
        .await;
    assert_eq!(result.unwrap(), Outcome::Current);
    assert!(seen.is_empty());
    server.abort();
}

#[test]
fn host_conn_server_address_registration_rejects_other_binds_and_uncertain_ports() {
    let unit = Unit::new();
    let wg = "192.0.2.10".parse().unwrap();
    let conn_server = || unit.host().registration_conn_server(wg);
    unit.implicit.set(true);
    unit.start(false);
    let fd = unit.proc_dir().join("fd/5");
    symlink("socket:[101]", &fd).unwrap();
    assert!(conn_server().is_err());
    fs::remove_file(fd).unwrap();
    assert_eq!(conn_server().unwrap().unwrap().port, 3774);
    fs::remove_file(unit.proc_dir().join("fd/4")).unwrap();
    assert!(conn_server().is_err());

    for ip in ["127.0.0.1", "192.0.2.20", "0.0.0.0", "192.0.2.10"] {
        fs::write(
            unit.proc_dir().join("cmdline"),
            format!("conn-server\0serve\0--listen={ip}:4200\0"),
        )
        .unwrap();
        if matches!(ip, "0.0.0.0" | "192.0.2.10") {
            assert_eq!(conn_server().unwrap().unwrap().port, 4200);
        } else {
            assert!(conn_server().is_err());
        }
    }
}

#[test]
fn host_conn_server_address_reads_only_conns_own_names() {
    let unit = Unit::new();
    let service = discover(&unit.fixture).unwrap().unwrap();
    let listener = |environment: &str| {
        let proc = tempfile::tempdir().unwrap();
        let dir = proc.path().join("42");
        fs::create_dir(&dir).unwrap();
        symlink("/bin/true", dir.join("exe")).unwrap();
        fs::write(dir.join("cmdline"), "conn-server\0serve\0").unwrap();
        fs::write(dir.join("environ"), format!("PATH=/bin\0{environment}")).unwrap();
        read_process(&service, 42, chrono::Utc::now(), proc.path(), false)
            .unwrap()
            .listener
    };
    let at = |port| Listener::parse(&["--host=127.0.0.1", port], None, None).unwrap();
    let other = "OLD_HOST=192.0.2.9\0OLD_PORT=4100\0HOST=192.0.2.9\0PORT=4100\0";
    assert!(listener(other) == Listener::parse(&[], None, None).unwrap());
    let named = format!("{other}CONN_PORT=4200\0CONN_HOST=127.0.0.1\0");
    assert!(listener(&named) == at("--port=4200"));
    let empty = format!("{other}CONN_PORT=\0CONN_HOST=\0");
    assert!(listener(&empty) == Listener::parse(&[], None, None).unwrap());
}

#[test]
fn host_conn_server_address_effective_flags_environment_wildcards_and_unresolved_binds() {
    let wg = "192.0.2.10".parse::<Ipv4Addr>().unwrap();
    let endpoint = |args: &[&str], host, port| {
        let listener = Listener::parse(args, host, port)?;
        listener.at(listener.local_ip(|| Some(wg))?, |_, _| Ok(3773))
    };
    for (args, host, port, expected) in [
        (
            &["--listen=192.0.2.10:4000", "--port", "5555"][..],
            Some("127.0.0.1"),
            None,
            "192.0.2.10:4000",
        ),
        (
            &["--host", "192.0.2.10", "--port=4001"],
            Some("127.0.0.1"),
            Some("2222"),
            "192.0.2.10:4001",
        ),
        (&[], Some("192.0.2.10"), Some("4002"), "192.0.2.10:4002"),
        (&[], None, None, "192.0.2.10:3773"),
        (&["--host=127.0.0.2"], None, None, "127.0.0.2:3773"),
        (&["--listen", "0.0.0.0:4003"], None, None, "127.0.0.1:4003"),
    ] {
        assert_eq!(endpoint(args, host, port).unwrap().to_string(), expected);
    }
    for bad in [
        &["--listen", ":bad"][..],
        &["--port=0"],
        &["--host"],
        &["--host=192.0.2.11"],
        &["--host=synthetic-private"],
    ] {
        assert_eq!(endpoint(bad, None, None), Err(UNAVAILABLE));
    }
    assert_eq!(
        Listener::parse(&[], None, None).unwrap().local_ip(|| None),
        Err(UNAVAILABLE)
    );
}

#[test]
fn host_conn_server_safety_provider_archived_invalid_and_stale_then_idle() {
    let f = Fixture::new(false);
    for (steps, problem) in [
        (&["env", "archived", "running", "logout"][..], BUSY),
        (&["env", "invalid", "logout"], CHECK_FAILED),
        (&["env", "refused", "logout"], CHECK_FAILED),
    ] {
        assert_eq!(f.converge(&[], steps).0["provider_cli_problem"], problem);
        assert_eq!(f.restarts.get(), 0);
    }
    fs::write(f.dir.path().join("replace"), "").unwrap();
    assert_eq!(
        f.converge(&[], &ADOPT[..5]).0["provider_cli_problem"],
        CHANGED
    );
    assert_eq!(f.restarts.get(), 0);
    fs::write(f.dir.path().join("refuse"), "").unwrap();
    assert_eq!(f.converge(&[], &[]).0["provider_cli_problem"], UNAVAILABLE);
    fs::remove_file(f.dir.path().join("refuse")).unwrap();
    assert_eq!(f.restarts.get(), 0);
    assert!(f.converge(&[], ADOPT).0["provider_cli_problem"].is_null());
    assert_eq!(f.restarts.get(), 1);
}

#[test]
fn host_conn_server_safety_account_environment_and_cli_errors_fail_closed() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    unit.failure.set("unreachable");
    assert_eq!(unit.adopt(&pin, &[]), Err(UNAVAILABLE));
    unit.failure.set("");
    assert_eq!(unit.adopt(&pin, &["health", "foreign"]), Err(UNAVAILABLE));
    fs::write(unit.fixture.dir.path().join("refuse"), "").unwrap();
    assert_eq!(unit.adopt(&pin, RUNS), Err(UNAVAILABLE));
    let mut service = discover(&unit.fixture).unwrap().unwrap();
    service.conn_server.account.uid += 1;
    assert!(matches!(
        unit.host().process(&service),
        Err(Unready {
            code: UNAVAILABLE,
            check: "owner"
        })
    ));
    fs::write(
        unit.proc_dir().join("environ"),
        b"OTHER=synthetic-private\0",
    )
    .unwrap();
    assert_eq!(unit.adopt(&pin, &[]), Err(UNAVAILABLE));
    unit.unchanged();
}

#[test]
fn host_conn_server_safety_failed_reload_repairs_without_a_swap_then_checks_idle_again() {
    let unit = Unit::new();
    let host = unit.host();
    let pin = unit.pin(true);
    fs::write(
        unit.proc_dir().join("environ"),
        b"PATH=/usr/bin:/bin\0SHELL=/bin/bash\0",
    )
    .unwrap();
    unit.failure.set("reload");
    let first = unit.converge(Some(&pin), &[]);
    assert_eq!(first["provider_cli_problem"], UNAVAILABLE);
    assert!(first["host_conn_server_error"].is_null());
    let unknown = host.observe_conn_server().unwrap();
    assert_eq!(unknown.active.as_deref(), Some(OLD));
    assert_eq!(unknown.outcome, HostConnServerOutcome::Unknown);
    assert!(host.needs_work());
    unit.unchanged();

    unit.failure.set("");
    let repair = unit.converge(None, &["env", "active", "logout"]);
    assert_eq!(repair["provider_cli_problem"], BUSY);
    assert_eq!(unit.fixture.reloads.get(), 2);
    unit.unchanged();
    let ready = unit
        .fixture
        .serve(RUNS, || host.observe_conn_server().unwrap());
    assert!(ready.healthy && ready.outcome == HostConnServerOutcome::Ready);
    let done = unit.converge(
        Some(&pin),
        &[IDLE, READY, &["env", "refresh", "logout"]].concat(),
    );
    assert!(done["host_conn_server_error"].is_null() && done["provider_cli_problem"].is_null());
    assert_eq!(*unit.calls.borrow(), ["try-restart"]);
    assert_eq!(
        fs::read_link(unit.current()).unwrap(),
        Path::new(&pin.identity.sha256)
    );
    assert!(!host.pending.exists());
}

#[test]
fn host_conn_server_cutover_combined_order_repairs_provider_files_before_idle_retry() {
    for missing in [false, true] {
        let unit = Unit::new();
        let host = unit.host();
        let pin = unit.pin(true);
        let service = discover(&unit.fixture).unwrap().unwrap();
        fs::write(
            unit.proc_dir().join("environ"),
            b"PATH=/custom/bin:/usr/bin:/bin\0SHELL=/bin/bash\0",
        )
        .unwrap();
        let (config, dropin, contents) = host.provider_paths(&service);
        fs::write(&dropin, &contents).unwrap();
        let expected = host
            .login(&service, host.process(&service).unwrap().as_ref())
            .unwrap()
            .render();
        if !missing {
            fs::write(&config, "PATH=/shims").unwrap();
        }
        let converge = |steps: &[&str]| unit.converge(Some(&pin), steps);
        let busy = converge(&["health", "env", "active", "logout"]);
        assert_eq!(busy["host_conn_server_problem"], BUSY);
        assert!(busy["host_conn_server_error"].is_null());
        assert_eq!(fs::read_to_string(&config).unwrap(), expected);
        assert_eq!(unit.fixture.reloads.get(), 1);
        assert!(host.pending.exists());
        unit.unchanged();

        let done = converge(&[IDLE, READY, &["env", "refresh", "logout"]].concat());
        for key in [
            "host_conn_server_problem",
            "host_conn_server_error",
            "provider_cli_problem",
        ] {
            assert!(done[key].is_null(), "{key}");
        }
        assert_eq!(
            fs::read_link(unit.current()).unwrap(),
            Path::new(&pin.identity.sha256)
        );
        assert_eq!(*unit.calls.borrow(), ["try-restart"]);
        assert!(host.correct(&host.process(&service).unwrap().unwrap()));
        assert_eq!(fs::read_to_string(dropin).unwrap(), contents);
        assert_eq!(unit.fixture.reloads.get(), 1);
        assert!(!host.pending.exists());
        assert!(!done.to_string().contains("synthetic-private"));
    }
}

#[test]
fn host_conn_server_cutover_adopts_pending_provider_login_on_upgrade_and_recovery() {
    for fail_health in [false, true] {
        let unit = Unit::new();
        let host = unit.host();
        let pin = unit.pin(true);
        let original = "PATH=/custom/bin:/usr/bin:/bin\0SHELL=/bin/bash\0";
        fs::write(unit.proc_dir().join("environ"), original).unwrap();
        let refresh = || {
            let prepared = host
                .prepare(&mut roles::Run::default(), true, false, false)?
                .unwrap();
            host.finish(prepared)
        };
        assert_eq!(
            unit.fixture.serve(&["env", "active", "logout"], refresh),
            Err(BUSY)
        );
        assert_eq!(unit.fixture.reloads.get(), 1);
        assert!(host.pending.exists());
        unit.unchanged();
        assert_eq!(
            fs::read_to_string(unit.proc_dir().join("environ")).unwrap(),
            original
        );
        let folder = unit.fixture.dir.path().join("system/conn-server.service.d");
        let env = fs::read(folder.join("orbit-provider.env")).unwrap();
        let dropin = fs::read(folder.join("99-orbit-provider.conf")).unwrap();
        if fail_health {
            assert_eq!(
                unit.adopt(&pin, &[IDLE, &["env", "unhealthy"], READY].concat()),
                Err("conn.host_conn_server_health_failed")
            );
            assert_eq!(
                fs::read_link(unit.current()).unwrap(),
                unit.root().join(OLD)
            );
            assert_eq!(*unit.calls.borrow(), ["try-restart", "restart"]);
        } else {
            unit.adopt(&pin, &[IDLE, READY].concat()).unwrap();
            assert_eq!(*unit.calls.borrow(), ["try-restart"]);
            assert_eq!(
                fs::read_link(unit.current()).unwrap(),
                Path::new(&pin.identity.sha256)
            );
        }
        let service = discover(&unit.fixture).unwrap().unwrap();
        let process = host.process(&service).unwrap().unwrap();
        assert!(host.correct(&process));
        assert!(process.path.contains("/custom/bin:/usr/bin:/bin"));
        assert_eq!(process.original_shell.as_deref(), Some("/bin/bash"));
        let restarts = unit.calls.borrow().len();
        unit.fixture
            .serve(&["env", "refresh", "logout"], refresh)
            .unwrap();
        assert!(!host.pending.exists());
        assert_eq!(unit.calls.borrow().len(), restarts);
        assert_eq!(fs::read(folder.join("orbit-provider.env")).unwrap(), env);
        assert_eq!(
            fs::read(folder.join("99-orbit-provider.conf")).unwrap(),
            dropin
        );
    }
}

#[test]
fn host_conn_server_cutover_leaves_unowned_incomplete_destinations_untouched() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    let target = unit.root().join(&pin.identity.sha256);
    fs::create_dir(&target).unwrap();
    let sentinel = target.join("unrelated");
    fs::write(&sentinel, "preserve").unwrap();
    assert_eq!(
        unit.adopt(&pin, &[]),
        Err("conn.host_conn_server_stage_failed")
    );
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "preserve");
    assert!(!target.join(".orbit-verified").exists());
    unit.unchanged();
}

#[test]
fn host_conn_server_cutover_never_repairs_an_unverified_running_release_in_place() {
    let unit = Unit::new();
    let pin = unit.pin(true);
    unit.adopt(&pin, &[IDLE, READY].concat()).unwrap();
    let pid = unit.pid.get();
    for file in [".orbit-verified", "sdk-host/index.mjs"] {
        let path = unit.current().join(file);
        let contents = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let observed = unit
            .fixture
            .serve(RUNS, || unit.host().observe_conn_server().unwrap());
        assert_eq!(observed.active.as_ref(), Some(&pin.identity.sha256));
        assert!(observed.healthy);
        assert_eq!(observed.outcome, HostConnServerOutcome::Unverified);
        assert_eq!(
            unit.adopt(&pin, &[]),
            Err("conn.host_conn_server_unverified")
        );
        assert!(!path.exists());
        assert_eq!(unit.pid.get(), pid);
        assert_eq!(*unit.calls.borrow(), ["try-restart"]);
        assert_eq!(
            fs::read_link(unit.current()).unwrap(),
            Path::new(&pin.identity.sha256)
        );
        fs::write(path, contents).unwrap();
    }
}

#[test]
fn host_conn_server_rollout_distinguishes_unreadable_service_and_process_from_removal() {
    let unit = Unit::new();
    let host = unit.host();
    let unreadable = unit.fixture.dir.path().join("unreadable");
    fs::write(&unreadable, "").unwrap();
    let report = host.observe_conn_server().unwrap();
    assert_eq!(report.outcome, HostConnServerOutcome::Unknown);
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("synthetic-private")
    );
    fs::remove_file(unreadable).unwrap();
    fs::remove_file(unit.proc_dir().join("environ")).unwrap();
    let report = host.observe_conn_server().unwrap();
    assert_eq!(report.outcome, HostConnServerOutcome::Unknown);
    assert!(!report.healthy);
    unit.fixture.units.borrow_mut().clear();
    assert!(host.observe_conn_server().is_none());
    unit.unchanged();
}

#[test]
fn host_conn_server_replay_linux_prompt_selects_matching_user_or_system_environment() {
    let unit = Unit::new();
    let host = unit.host();
    assert!(
        matches!(host.relay_prompt("other"), Err(e) if e.starts_with("conn.environment_mismatch:"))
    );
    assert!(unit.endpoints.borrow().is_empty());
    let mut second = unit.fixture.units.borrow()[0].clone();
    second.source = unit.fixture.dir.path().join("user").join(SYSTEMD_UNIT);
    second.user = RunAs::Owner(unit.fixture.account.clone());
    second
        .program
        .extend(["--state-dir".to_owned(), "/fixture/second-state".to_owned()]);
    unit.fixture.units.borrow_mut().push(second);
    assert!(host.relay_prompt("second").is_ok());
    assert!(host.relay_prompt("fixture").is_ok());
    assert_eq!(unit.endpoints.borrow().len(), 2);
    assert!(matches!(
        discover(&unit.fixture),
        Err("conn.host_conn_server_ambiguous")
    ));
}
