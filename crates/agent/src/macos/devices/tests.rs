//! A fixture Mac behind the real supervisor, user job, definitions and loopback probes.
pub(in crate::macos) mod relay;

use super::super::{context, orders};
use super::*;
use orbit_proto::{
    ActionResult, action,
    host_link::{DeviceSettings, Identity, Node},
    state::NodeState,
    tool_pins::{DEVICE_TOOLS, DeviceTool},
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt as _,
    sync::atomic::{AtomicBool, AtomicU16, Ordering},
};

const LOGIN_WINDOW: u32 = 0;
const SECRET: &str = "synthetic-bearer";

/// A loopback HTTP server that answers one status.
struct Server {
    port: u16,
    status: Arc<AtomicU16>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    fn start(listener: TcpListener) -> Self {
        let port = listener.local_addr().unwrap().port();
        let status = Arc::new(AtomicU16::new(200));
        let stop = Arc::new(AtomicBool::new(false));
        let (answer, stopped) = (Arc::clone(&status), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                let mut stream = stream.unwrap();
                let mut request = [0; 512];
                let read = stream.read(&mut request).unwrap_or(0);
                let request = String::from_utf8_lossy(&request[..read]);
                let known = ["GET /readyz ", "GET /health "]
                    .iter()
                    .any(|line| request.starts_with(line));
                let code = if known {
                    answer.load(Ordering::Acquire)
                } else {
                    404
                };
                let _ = write!(stream, "HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n");
            }
        });
        Self {
            port,
            status,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        let _ = self.thread.take().unwrap().join();
    }
}

struct State {
    now: Instant,
    console: u32,
    fail_install: bool,
    /// Gets an off order while the next install runs.
    switch_off: Option<Arc<Supervisor>>,
    fail_bootstrap: bool,
    /// What the Hub answers now. `None` while it is out of reach.
    policy: Option<orbit_proto::managed::Inventory>,
    /// `launchctl` does not answer when asked to stop the engine.
    stuck_engine: bool,
    xcode: bool,
    installs: Vec<String>,
    /// Successful `bootstrap` calls by label.
    starts: Vec<String>,
    services: BTreeMap<String, (u32, Server)>,
    /// Holds the port chosen for the engine's next start, so nothing else can take it before the engine has it.
    engine_listener: Option<TcpListener>,
    next_pid: u32,
}

struct Mac {
    dir: tempfile::TempDir,
    uid: u32,
    state: Mutex<State>,
}

impl Mac {
    fn new() -> Arc<Self> {
        let dir = tempfile::tempdir().unwrap();
        let uid = super::super::host::effective_uid();
        let mac = Self {
            dir,
            uid,
            state: Mutex::new(State {
                now: Instant::now(),
                console: uid,
                fail_install: false,
                switch_off: None,
                fail_bootstrap: false,
                stuck_engine: false,
                policy: Some(node_policy(false)),
                xcode: true,
                installs: Vec::new(),
                starts: Vec::new(),
                services: BTreeMap::new(),
                engine_listener: None,
                next_pid: 100,
            }),
        };
        fs::create_dir(mac.home()).unwrap();
        mac.android(true);
        Arc::new(mac)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// How many installs and service starts ran.
    fn counts(&self) -> (usize, usize) {
        let state = self.state();
        (state.installs.len(), state.starts.len())
    }

    fn home(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("user")
    }

    fn devices_dir(&self) -> PathBuf {
        job::state_dir(&self.home())
    }

    fn node(&self) -> PathBuf {
        self.home().join("brew/opt/node/bin/node")
    }

    fn npm(&self) -> PathBuf {
        self.home().join("npm")
    }

    fn android(&self, installed: bool) {
        let sdk = job::android_sdk(&self.home());
        for tool in [
            "platform-tools/adb",
            "emulator/emulator",
            "cmdline-tools/latest/bin/avdmanager",
        ] {
            executable(&sdk.join(tool));
        }
        if !installed {
            fs::remove_file(sdk.join("emulator/emulator")).unwrap();
        }
    }

    fn package(&self, tool: &DeviceTool, version: &str) {
        let root = self.npm().join(tool.package);
        for entry in ["dist/server/cli.mjs", "dist/src/internal/daemon.js"] {
            write(&root.join(entry), "");
        }
        write(
            &root.join("package.json"),
            &json!({ "version": version }).to_string(),
        );
    }

    fn supervisor(self: &Arc<Self>) -> Arc<Supervisor> {
        let dir = self.dir.path();
        Arc::new(Supervisor::with_host(
            dir,
            "mini",
            Arc::new(MacSync::new(dir.display().to_string())),
            Arc::default(),
            Box::new(Arc::clone(self)),
        ))
    }

    /// An enabled supervisor with healthy services.
    fn ready(self: &Arc<Self>) -> Arc<Supervisor> {
        let supervisor = self.supervisor();
        supervisor.converge(order(true)).unwrap();
        supervisor.supervise();
        assert_eq!(statuses(&supervisor), Some((Status::Ready, Status::Ready)));
        supervisor
    }

    fn pass(&self, supervisor: &Supervisor, seconds: u64) {
        self.state().now += Duration::from_secs(seconds);
        supervisor.supervise();
    }

    fn definition(&self, label: &str) -> plist::Dictionary {
        plist::Value::from_file(self.devices_dir().join(format!("{label}.plist")))
            .unwrap()
            .into_dictionary()
            .unwrap()
    }

    fn answer(&self, label: &str, status: u16) {
        self.state().services[label]
            .1
            .status
            .store(status, Ordering::Release);
    }

    fn launchctl(&self, args: &[&str]) -> io::Result<i32> {
        let mut state = self.state();
        Ok(match args {
            ["bootstrap", domain, path] => {
                assert_eq!(*domain, format!("gui/{}", self.uid));
                if state.fail_bootstrap {
                    return Ok(5);
                }
                let label = Path::new(path).file_stem().unwrap().to_str().unwrap();
                let definition = self.definition(label);
                assert_eq!(definition["Label"].as_string(), Some(label));
                let listener = if label == job::ENGINE {
                    let listener = state.engine_listener.take().unwrap();
                    let port = listener.local_addr().unwrap().port();
                    assert_eq!(argument(&definition, "--port"), port.to_string());
                    listener
                } else {
                    free_listener().unwrap()
                };
                assert!(!state.services.contains_key(label), "duplicate {label}");
                let pid = state.next_pid;
                state.next_pid += 1;
                let server = Server::start(listener);
                if label == job::DRIVER {
                    let file = self.devices_dir().join("daemon.json");
                    let body = json!({"pid": pid, "httpPort": server.port, "token": format!("{SECRET}-{pid}")});
                    orbit_atomic_file::publish_file(&file, body.to_string().as_bytes(), 0o600)
                        .unwrap();
                }
                state.services.insert(label.into(), (pid, server));
                state.starts.push(label.into());
                0
            }
            [verb, service] => {
                let label = service.rsplit('/').next().unwrap();
                let loaded = state.services.contains_key(label);
                match *verb {
                    "bootout" if label == job::ENGINE && state.stuck_engine => {
                        return Err(io::Error::other("launchctl did not answer"));
                    }
                    "bootout" if loaded => {
                        state.services.remove(label);
                        0
                    }
                    "bootout" => 3,
                    "print" if loaded => 0,
                    "print" => job::NO_SERVICE,
                    _ => panic!("unexpected launchctl {args:?}"),
                }
            }
            _ => panic!("unexpected launchctl {args:?}"),
        })
    }
}

impl Host for Arc<Mac> {
    fn now(&self) -> Instant {
        self.state().now
    }

    fn primary(&self) -> Option<User> {
        Some(User {
            uid: self.uid,
            home: self.home(),
        })
    }

    fn console(&self) -> Option<u32> {
        Some(self.state().console)
    }

    fn tools(&self, desired: &Desired) -> Result<Tools, Missing> {
        job::find(&self.node(), Some(&self.npm()), desired)
    }

    fn write(&self, tool: &ToolOrderParams) -> Result<Value, ActionError> {
        assert_eq!(self.state().console, self.uid, "wrote for an absent user");
        // Only the supervisor's own writes stop the services first.
        assert!(tool.id.is_some() || self.state().services.is_empty());
        let version = tool.desired_version.as_deref();
        self.state().installs.push(format!(
            "{} {}@{}",
            tool.manager,
            tool.package,
            version.unwrap_or("any")
        ));
        let switch_off = self.state().switch_off.take();
        if let Some(supervisor) = switch_off {
            supervisor.converge(order(false)).unwrap();
            assert_eq!(supervisor.digest(), Some(order(false).digest()));
        }
        if self.state().fail_install {
            // As npm prints a failed download.
            let output = format!("exited with status 1: GET https://registry.test/?token={SECRET}");
            return Err(ActionError::coded("tool.write_failed", output).with_step(SECRET));
        }
        match version {
            None => executable(&self.node()),
            Some(version) => {
                let wanted = |known: &&DeviceTool| known.package == tool.package;
                self.package(DEVICE_TOOLS.iter().find(wanted).unwrap(), version);
            }
        }
        Ok(json!({"status": "installed", "id": tool.id, "installed_version": version}))
    }

    fn policy(&self) -> Option<orbit_proto::managed::Inventory> {
        self.state().policy.clone()
    }

    fn engine_port(&self) -> io::Result<u16> {
        let listener = free_listener()?;
        let port = listener.local_addr()?.port();
        self.state().engine_listener = Some(listener);
        Ok(port)
    }

    fn execute(&self, uid: u32, job: &Job) -> io::Result<()> {
        assert_eq!(uid, self.uid);
        // The job crosses a process boundary as JSON, so nothing secret may be in it.
        let wire = serde_json::to_string(job).unwrap();
        assert!(!wire.contains(SECRET));
        // Another process that wants the engine's port after it was chosen and before the engine starts.
        let rival = match job {
            Job::Start { engine_port, .. } => {
                Some(TcpListener::bind((Ipv4Addr::LOCALHOST, *engine_port)))
            }
            Job::Stop => None,
        };
        let applied =
            serde_json::from_str::<Job>(&wire)
                .unwrap()
                .apply(&self.home(), uid, |args| self.launchctl(args));
        if let Some(rival) = rival {
            assert_eq!(rival.unwrap_err().kind(), io::ErrorKind::AddrInUse);
        }
        applied
    }

    fn services(&self, _: u32) -> io::Result<[Option<Service>; 2]> {
        let state = self.state();
        Ok(job::LABELS.map(|label| {
            state.services.get(label).map(|(pid, _)| Service {
                state: Some("running".into()),
                pid: Some(*pid),
            })
        }))
    }

    fn ios_scale(&self, _: &str) -> Option<f64> {
        Some(3.0)
    }

    fn sdks(&self, user: &User) -> Sdks {
        let developer = user.home.join("Xcode/Developer");
        executable(&developer.join("usr/bin/simctl"));
        let xcode = self.state().xcode;
        Sdks {
            xcode: host::xcode(xcode.then_some(developer.as_path()), || true),
            android: host::android(&user.home),
        }
    }
}

/// One pass that fails the test, not hangs it, when it waits for something.
fn pass_in_time(mac: &Arc<Mac>, supervisor: &Arc<Supervisor>, seconds: u64) {
    let (done, passed) = std::sync::mpsc::channel();
    let (mac, supervisor) = (Arc::clone(mac), Arc::clone(supervisor));
    std::thread::spawn(move || {
        mac.pass(&supervisor, seconds);
        let _ = done.send(());
    });
    passed
        .recv_timeout(Duration::from_secs(20))
        .expect("supervision goes on during another package write");
}

/// The Hub's inventory with a Homebrew Node.
fn node_policy(pinned: bool) -> orbit_proto::managed::Inventory {
    orbit_proto::managed::Inventory {
        tools: vec![orbit_proto::managed::Tool {
            manager: "brew".into(),
            package: "node".into(),
            pinned,
            ..Default::default()
        }],
        processes: Vec::new(),
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn executable(path: &Path) {
    write(path, "");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn argument(definition: &plist::Dictionary, name: &str) -> String {
    let args = definition["ProgramArguments"].as_array().unwrap();
    let at = args
        .iter()
        .position(|arg| arg.as_string() == Some(name))
        .unwrap();
    args[at + 1].as_string().unwrap().into()
}

fn order(enabled: bool) -> DevicesOrder {
    DevicesOrder {
        settings: DeviceSettings {
            enabled,
            allow_agents: false,
        },
        identity: enabled.then(|| Identity {
            target: Node {
                node: "mini".into(),
                wireguard_ip: Ipv4Addr::new(10, 44, 0, 9),
                wireguard_network: "10.44.0.0/24".into(),
            },
            hub_key: [7; 32],
        }),
    }
}

fn statuses(supervisor: &Supervisor) -> Option<(Status, Status)> {
    let devices = supervisor.platforms()?;
    Some((devices.ios.unwrap(), devices.android.unwrap()))
}

const STARTING: Option<(Status, Status)> = Some((Status::Starting, Status::Starting));

fn endpoints(supervisor: &Supervisor) -> Option<Endpoints> {
    supervisor.endpoints().borrow().clone()
}

fn detail(supervisor: &Supervisor) -> String {
    supervisor.snapshot().detail.unwrap_or_default()
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o777
}

#[test]
fn devices_lifecycle_installs_pins_in_order_and_runs_once_on_loopback() {
    let mac = Mac::new();
    let supervisor = mac.supervisor();
    supervisor.supervise();
    assert_eq!((supervisor.platforms(), supervisor.digest()), (None, None));

    // The order alone installs nothing, so its receipt never waits for a package manager.
    supervisor.converge(order(true)).unwrap();
    assert!(mac.state().installs.is_empty());
    assert_eq!(statuses(&supervisor), STARTING);
    assert_eq!(supervisor.digest(), Some(order(true).digest()));
    supervisor.supervise();
    assert_eq!(
        mac.state().installs,
        [
            "brew node@any",
            "npm expo-device-hub@0.22.1",
            "npm agent-device@0.21.36"
        ]
    );
    assert_eq!(mac.state().starts, job::LABELS);

    let live = endpoints(&supervisor).unwrap();
    let ports = [live.engine.port(), live.driver.port(), device_relay::PORT];
    assert!(live.engine.ip().is_loopback() && live.driver.ip().is_loopback());
    assert!(ports[0] != ports[1] && !ports[..2].contains(&ports[2]));
    assert_eq!(*live.driver_token, format!("{SECRET}-101"));
    assert!(!format!("{live:?}").contains(SECRET));

    let engine = mac.definition(job::ENGINE);
    assert_eq!(argument(&engine, "--host"), "127.0.0.1");
    assert_eq!(argument(&engine, "--port"), ports[0].to_string());
    let driver = mac.definition(job::DRIVER);
    let env = driver["EnvironmentVariables"].as_dictionary().unwrap();
    assert_eq!(
        env["AGENT_DEVICE_STATE_DIR"].as_string(),
        mac.devices_dir().to_str()
    );
    assert_eq!(
        env["AGENT_DEVICE_DAEMON_SERVER_MODE"].as_string(),
        Some("http")
    );
    assert_eq!(mode(&mac.devices_dir()), 0o700);
    for label in job::LABELS {
        let plist = mac.devices_dir().join(format!("{label}.plist"));
        assert_eq!(mode(&plist), 0o600);
        assert!(!fs::read_to_string(plist).unwrap().contains(SECRET));
    }
    assert!(!mac.home().join("Library/LaunchAgents").exists());
    let saved = mac.dir.path().join("devices.json");
    assert_eq!(mode(&saved), 0o600);
    assert!(!fs::read_to_string(saved).unwrap().contains(SECRET));

    // A reconnect repeats the order, and allowing agents changes only the order. A new Agent process adopts both services.
    let mut agents = order(true);
    agents.settings.allow_agents = true;
    for next in [order(true), agents.clone()] {
        supervisor.converge(next).unwrap();
        supervisor.supervise();
    }
    let restarted = mac.supervisor();
    assert_eq!(endpoints(&restarted), None);
    restarted.supervise();
    assert_eq!(restarted.digest(), Some(agents.digest()));
    assert_eq!(endpoints(&restarted), Some(live));
    assert_eq!(mac.counts(), (3, 2));
}

#[test]
fn devices_lifecycle_follows_the_console_user() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    for other in [LOGIN_WINDOW, mac.uid + 1] {
        mac.state().console = other;
        supervisor.supervise();
        assert!(mac.state().services.is_empty());
        assert_eq!(endpoints(&supervisor), None);
        assert_eq!(statuses(&supervisor), STARTING);
        assert!(detail(&supervisor).contains("log in"));
        assert!(!mac.devices_dir().join("daemon.json").exists());
        // An Agent that starts at the login window starts nothing either.
        let restarted = mac.supervisor();
        restarted.supervise();
        assert!(mac.state().services.is_empty());

        mac.state().console = mac.uid;
        supervisor.supervise();
        assert_eq!(mac.state().services.len(), 2);
        assert_eq!(statuses(&supervisor), Some((Status::Ready, Status::Ready)));
    }
    assert_eq!(mac.state().installs.len(), 3);
}

#[test]
fn devices_lifecycle_updates_restart_and_failures_retry() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    let before = endpoints(&supervisor).unwrap();
    let [_, engine, driver] = &DEVICE_TOOLS;

    // While another package write runs, the files prove nothing: the healthy pair stays.
    mac.package(driver, "0.1.0");
    let writes = supervisor.sync.mutation_lock();
    let writing = writes.blocking_lock();
    supervisor.supervise();
    assert_eq!(endpoints(&supervisor).as_ref(), Some(&before));
    drop(writing);

    // A pin the disk does not hold stops both, and a failed update never leaves them ready.
    mac.state().fail_install = true;
    supervisor.supervise();
    assert_eq!(endpoints(&supervisor), None);
    assert_eq!(statuses(&supervisor), STARTING);
    assert_eq!(
        detail(&supervisor),
        "could not install agent-device; trying again"
    );
    assert!(mac.state().services.is_empty());
    mac.state().fail_install = false;
    mac.pass(&supervisor, 29);
    assert_eq!(mac.state().installs.len(), 4);
    mac.pass(&supervisor, 1);
    assert_eq!(mac.state().installs.len(), 5);
    let updated = endpoints(&supervisor).unwrap();
    assert_ne!(updated.driver_token, before.driver_token);

    // The Hub's own Tool order may repair a failed install first. Nothing waits for the retry then.
    mac.package(driver, "0.1.0");
    mac.state().fail_install = true;
    supervisor.supervise();
    assert_eq!(statuses(&supervisor), STARTING);
    mac.state().fail_install = false;
    mac.package(driver, driver.version.unwrap());
    mac.pass(&supervisor, 5);
    assert_eq!(statuses(&supervisor), Some((Status::Ready, Status::Ready)));
    let installs = mac.counts().0;

    // An upgraded Node restarts both without an install.
    let cellar = mac.home().join("brew/Cellar/node/27/bin/node");
    executable(&cellar);
    fs::remove_file(mac.node()).unwrap();
    std::os::unix::fs::symlink(&cellar, mac.node()).unwrap();
    supervisor.supervise();
    assert_eq!(mac.counts().0, installs);
    let program = &mac.definition(job::ENGINE)["ProgramArguments"];
    assert_eq!(program.as_array().unwrap()[0].as_string(), cellar.to_str());

    // A failed start leaves neither service, and the next one waits.
    mac.package(engine, "0.1.0");
    mac.state().fail_bootstrap = true;
    supervisor.supervise();
    assert!(mac.state().services.is_empty());
    assert!(detail(&supervisor).contains("could not start"));
    mac.state().fail_bootstrap = false;
    mac.pass(&supervisor, 5);
    assert!(mac.state().services.is_empty());
    mac.pass(&supervisor, 25);
    assert_eq!(statuses(&supervisor), Some((Status::Ready, Status::Ready)));
}

/// [`Mac::execute`] sets a rival on the engine's port at every start.
#[test]
fn devices_lifecycle_no_rival_takes_the_engine_port_before_a_start_or_restart() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    let first = endpoints(&supervisor).unwrap().engine;

    // The running engine still holds its port when the next one is chosen.
    mac.answer(job::ENGINE, 503);
    mac.pass(&supervisor, 5);
    mac.pass(&supervisor, 60);
    let second = endpoints(&supervisor).unwrap().engine;
    assert_ne!(second, first);

    // A failed start leaves nothing that keeps the next one from its port.
    mac.answer(job::ENGINE, 503);
    mac.pass(&supervisor, 5);
    mac.state().fail_bootstrap = true;
    mac.pass(&supervisor, 60);
    assert!(mac.state().services.is_empty());
    mac.state().fail_bootstrap = false;
    mac.pass(&supervisor, 30);
    let third = endpoints(&supervisor).unwrap().engine;
    let engine = mac.definition(job::ENGINE);
    assert_eq!(argument(&engine, "--port"), third.port().to_string());
    assert_eq!(mac.state().starts.len(), 6);
}

#[test]
fn devices_lifecycle_opt_out_leaves_screen_and_shared_tools() {
    let mac = Mac::new();
    // Screen is off and has no files. Its later setup is not this switch's.
    let supervisor = mac.ready();
    let screen = [
        mac.home().join(".orbit/remote-control/node.json"),
        mac.home()
            .join("Library/LaunchAgents/dev.hardimpact.orbit.remote-control.plist"),
        mac.dir.path().join("host-remote-control.json"),
    ];
    for file in &screen {
        write(file, "screen");
    }

    supervisor.converge(order(false)).unwrap();
    assert!(mac.state().services.is_empty());
    assert_eq!(endpoints(&supervisor), None);
    assert_eq!(supervisor.platforms(), None);
    assert_eq!(supervisor.digest(), Some(order(false).digest()));
    for label in job::LABELS {
        assert!(!mac.devices_dir().join(format!("{label}.plist")).exists());
    }
    assert!(!mac.devices_dir().join("daemon.json").exists());
    for file in &screen {
        assert_eq!(fs::read_to_string(file).unwrap(), "screen");
    }
    assert!(mac.node().exists());
    assert!(mac.npm().join("agent-device/package.json").exists());
    mac.pass(&supervisor, 5);
    let restarted = mac.supervisor();
    restarted.supervise();
    assert_eq!(restarted.digest(), Some(order(false).digest()));
    assert_eq!(mac.counts(), (3, 2));

    // Without a record, an off order still stops what an earlier one left.
    supervisor.converge(order(true)).unwrap();
    supervisor.supervise();
    assert_eq!(mac.state().services.len(), 2);
    fs::remove_file(mac.dir.path().join("devices.json")).unwrap();
    supervisor.supervise();
    assert_eq!((supervisor.digest(), endpoints(&supervisor)), (None, None));
    supervisor.converge(order(false)).unwrap();
    assert!(mac.state().services.is_empty());

    // A Mac that leaves its fleet keeps no service and no order.
    let supervisor = mac.ready();
    supervisor.retire().unwrap();
    assert!(mac.state().services.is_empty());
    assert!(!mac.dir.path().join("devices.json").exists());
}

#[test]
fn devices_lifecycle_off_order_does_not_wait_for_an_install() {
    let mac = Mac::new();
    let supervisor = mac.supervisor();
    supervisor.converge(order(true)).unwrap();
    mac.state().switch_off = Some(Arc::clone(&supervisor));
    supervisor.supervise();
    // The running install ends, no further one starts, and nothing runs.
    assert_eq!(mac.counts(), (1, 0));
    assert_eq!(supervisor.platforms(), None);
}

/// The supervisor of a fixture Mac called `mini`, and the order that turns its devices on, for the tests of what brings one.
pub(in crate::macos) fn fixture() -> (Arc<Supervisor>, DevicesOrder) {
    (Mac::new().supervisor(), order(true))
}

/// An Agent's context around `supervisor`, for the Hub's orders.
fn agent(supervisor: &Arc<Supervisor>) -> context::MacContext {
    let mut ctx = context::tests::ctx();
    ctx.node = "mini".into();
    ctx.devices = Arc::clone(supervisor);
    ctx
}

/// The `tool.converge` a Hub sends for a Mac's devices, with its own version of the driver.
fn tool_order(ctx: &context::MacContext, driver_version: &str) -> Vec<Value> {
    let [node, engine, driver] = &DEVICE_TOOLS;
    let versions = [None, engine.version, Some(driver_version)];
    let tools: Vec<_> = [node, engine, driver]
        .into_iter()
        .zip(versions)
        .enumerate()
        .map(|(id, (tool, version))| {
            json!({"id": id, "manager": tool.manager, "package": tool.package, "desired_version": version, "devices": true})
        })
        .collect();
    let params = json!({"repositories": [], "tools": tools});
    let result = orders::dispatch_order(ctx, action::TOOL_CONVERGE, &params);
    assert!(result.ok, "{:?}", result.error);
    // The journal keeps this receipt and the Hub gets it.
    assert!(!serde_json::to_string(&result).unwrap().contains(SECRET));
    result.output["tools"].as_array().unwrap().clone()
}

#[test]
fn devices_lifecycle_hub_orders_wait_for_the_console_user() {
    let mac = Mac::new();
    let supervisor = mac.supervisor();
    let ctx = agent(&supervisor);
    let pin = DEVICE_TOOLS[2].version.unwrap();
    for other in [LOGIN_WINDOW, mac.uid + 1] {
        mac.state().console = other;
        let enabled = orders::dispatch_order(&ctx, action::DEVICES_CONVERGE, &json!(order(true)));
        assert!(enabled.ok);
        let results = tool_order(&ctx, pin);
        for (id, result) in results.iter().enumerate() {
            assert_eq!(
                (&result["status"], &result["id"]),
                (&json!("waiting"), &json!(id))
            );
        }
        supervisor.supervise();
        assert_eq!(mac.counts(), (0, 0));
    }

    // A caller's own Tool order does not wait. This one fails at its version, before any package manager runs.
    let tool =
        json!({"id": 1, "manager": "npm", "package": "agent-device", "desired_version": "^1"});
    let refused = orders::dispatch_order(&ctx, action::TOOL_INSTALL, &tool);
    assert_eq!(refused.error_code.as_deref(), Some("validation.failed"));
    let refused = orders::dispatch_order(&ctx, action::TOOL_CONVERGE, &json!({"tools": [tool]}));
    assert_eq!(
        refused.output["tools"][0]["error_code"],
        "validation.failed"
    );

    // After the login either order may come first. Both write under the same user.
    mac.state().console = mac.uid;
    supervisor.supervise();
    assert_eq!(mac.counts(), (3, 2));
    assert_eq!(statuses(&supervisor), Some((Status::Ready, Status::Ready)));
    assert!(
        tool_order(&ctx, pin)
            .iter()
            .all(|r| r["status"] == "installed")
    );

    // Simulators that went off meanwhile take no Tool either.
    supervisor.converge(order(false)).unwrap();
    assert!(
        tool_order(&ctx, pin)
            .iter()
            .all(|r| r["status"] == "waiting")
    );
}

#[test]
fn devices_lifecycle_keeps_the_hubs_versions_over_this_builds_pins() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    let ctx = agent(&supervisor);
    let before = endpoints(&supervisor).unwrap();
    let manifest = mac.npm().join("agent-device/package.json");
    let installed = || fs::read_to_string(&manifest).unwrap();

    // The Hub updated first. Its version runs, across idle passes, a repeated order and an Agent restart.
    tool_order(&ctx, "0.99.0");
    let writes = mac.counts().0;
    supervisor.supervise();
    assert_ne!(endpoints(&supervisor).unwrap(), before);
    supervisor.converge(order(true)).unwrap();
    let restarted = mac.supervisor();
    for current in [&supervisor, &restarted, &restarted] {
        mac.pass(current, 5);
        assert_eq!(statuses(current), Some((Status::Ready, Status::Ready)));
    }
    assert!(installed().contains("0.99.0"));
    assert_eq!(mac.counts(), (writes, 4));

    // A version whose install failed, or that came at the login window, is the one installed later.
    let ctx = agent(&restarted);
    mac.state().fail_install = true;
    let failed = tool_order(&ctx, "0.99.1");
    assert_eq!(failed[2]["error_code"], "tool.write_failed");
    assert_eq!(
        failed[2]["error"],
        "tool.write_failed: could not install or update npm package agent-device"
    );
    mac.state().fail_install = false;
    mac.pass(&restarted, 5);
    assert!(installed().contains("0.99.1"));
    mac.state().console = LOGIN_WINDOW;
    tool_order(&ctx, "0.99.2");
    restarted.supervise();
    assert!(installed().contains("0.99.1"));
    mac.state().console = mac.uid;
    restarted.supervise();
    assert!(installed().contains("0.99.2"));
    assert_eq!(statuses(&restarted), Some((Status::Ready, Status::Ready)));
}

#[test]
fn devices_lifecycle_maintenance_updates_a_device_node_after_the_login() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    let ctx = agent(&supervisor);
    let update = |params: Value| orders::dispatch_order(&ctx, action::TOOL_UPDATE, &params);
    let device_node = json!({"id": 7, "manager": "brew", "package": "node", "devices": true});
    let ready = Some((Status::Ready, Status::Ready));
    let writes = || mac.counts().0;

    // Logged in, it is written at once.
    assert_eq!(update(device_node.clone()).output["status"], "installed");
    assert_eq!(writes(), 4);

    // At the login window and for another user it waits, also across an Agent restart, and then runs once.
    for (other, total) in [(LOGIN_WINDOW, 5), (mac.uid + 1, 6)] {
        mac.state().console = other;
        for _ in 0..2 {
            let waiting = update(device_node.clone());
            assert!(waiting.ok);
            assert_eq!(waiting.output["status"], "waiting");
        }
        supervisor.supervise();
        assert_eq!(writes(), total - 1);
        // A Node its caller owns does not wait. This order fails at its version, before Homebrew runs.
        let owned = json!({"manager": "brew", "package": "node", "desired_version": "26"});
        assert_eq!(
            update(owned).error_code.as_deref(),
            Some("validation.failed")
        );

        mac.state().console = mac.uid;
        let restarted = mac.supervisor();
        restarted.supervise();
        assert_eq!(mac.state().installs.last().unwrap(), "brew node@any");
        assert_eq!((writes(), statuses(&restarted)), (total, ready));
        mac.pass(&restarted, 5);
        assert_eq!(writes(), total);
    }

    // A failed one never keeps the devices down.
    let postpone = || {
        mac.state().console = LOGIN_WINDOW;
        assert_eq!(update(device_node.clone()).output["status"], "waiting");
        supervisor.supervise();
    };
    postpone();
    mac.state().console = mac.uid;
    mac.state().fail_install = true;
    supervisor.supervise();
    assert_eq!((writes(), statuses(&supervisor)), (7, ready));
    mac.state().fail_install = false;

    // Simulators that went off drop the update.
    postpone();
    supervisor.converge(order(false)).unwrap();
    supervisor.converge(order(true)).unwrap();
    mac.state().console = mac.uid;
    supervisor.supervise();
    assert_eq!((writes(), statuses(&supervisor)), (7, ready));

    // A failed one tells the Hub its code and package, never what the package manager printed.
    mac.state().fail_install = true;
    let failed = update(device_node.clone());
    assert!(!failed.ok);
    assert_eq!(failed.error_code.as_deref(), Some("tool.write_failed"));
    let receipt = serde_json::to_string(&failed).unwrap();
    assert!(receipt.contains("could not install or update brew package node"));
    assert!(!receipt.contains(SECRET));
}

#[test]
fn devices_lifecycle_postponed_update_needs_the_hubs_current_policy() {
    let ready = Some((Status::Ready, Status::Ready));
    // Pinned while this Mac was off, no longer managed, and still unpinned.
    for (answer, updates) in [
        (node_policy(true), 0),
        (Default::default(), 0),
        (node_policy(false), 1),
    ] {
        let mac = Mac::new();
        let supervisor = mac.ready();
        // The cache on disk still says that Node is managed and not pinned.
        supervisor.sync.set_managed(node_policy(false));
        mac.state().console = LOGIN_WINDOW;
        let order = json!({"id": 7, "manager": "brew", "package": "node", "devices": true});
        let waiting = orders::dispatch_order(&agent(&supervisor), action::TOOL_UPDATE, &order);
        assert_eq!(waiting.output["status"], "waiting");
        supervisor.supervise();

        // It starts again before the Hub answers, and its user logs in: the devices run, and nothing is written.
        mac.state().policy = None;
        mac.state().console = mac.uid;
        let restarted = mac.supervisor();
        assert_eq!(restarted.sync.managed_inventory(), node_policy(false));
        let before = mac.counts();
        for _ in 0..8 {
            mac.pass(&restarted, 5);
            assert_eq!(statuses(&restarted), ready);
        }
        assert_eq!(mac.counts(), (before.0, before.1 + 2));

        // A long upgrade of something else holds the package lock when the next question is due. The devices stay ready,
        // and a switch to another user still stops them at once.
        let writes = restarted.sync.mutation_lock();
        let writing = writes.blocking_lock();
        for _ in 0..8 {
            pass_in_time(&mac, &restarted, 5);
            assert_eq!(statuses(&restarted), ready);
        }
        mac.state().console = mac.uid + 1;
        pass_in_time(&mac, &restarted, 5);
        assert!(mac.state().services.is_empty());
        assert_eq!(endpoints(&restarted), None);
        assert_eq!(statuses(&restarted), STARTING);
        assert!(detail(&restarted).contains("log in"));
        drop(writing);
        mac.state().console = mac.uid;
        restarted.supervise();
        assert_eq!(statuses(&restarted), ready);
        assert_eq!(mac.counts(), (before.0, before.1 + 4));

        // The Hub's answer decides, once. Without an update the running services stay as they are.
        mac.state().policy = Some(answer);
        for _ in 0..8 {
            mac.pass(&restarted, 5);
            assert_eq!(statuses(&restarted), ready);
        }
        assert_eq!(
            mac.counts(),
            (before.0 + updates, before.1 + 4 + 2 * updates)
        );
    }
}

#[test]
fn devices_lifecycle_node_removal_waits_until_both_services_stopped() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _runtime = runtime.enter();
    let mac = Mac::new();
    let supervisor = mac.ready();
    let ctx = agent(&supervisor);
    let remove = || orders::dispatch_order(&ctx, action::NODE_REMOVE, &json!({}));
    let running = || mac.state().services.keys().cloned().collect::<Vec<_>>();

    // The engine's failure neither spares the driver nor lets this Agent leave.
    mac.state().stuck_engine = true;
    let refused = remove();
    assert!(!refused.ok);
    assert_eq!(refused.error_code.as_deref(), Some("devices.setup_failed"));
    assert_eq!(running(), [job::ENGINE]);
    assert_eq!(endpoints(&supervisor), None);

    // It still supervises what is left, also as a new process: a console switch stops it.
    mac.state().stuck_engine = false;
    mac.state().console = LOGIN_WINDOW;
    let restarted = mac.supervisor();
    restarted.supervise();
    assert!(running().is_empty());
    mac.state().console = mac.uid;
    supervisor.supervise();
    assert_eq!(running().len(), 2);

    let removed = remove();
    assert!(removed.ok, "{:?}", removed.error);
    assert!(running().is_empty());
    assert!(!mac.dir.path().join("devices.json").exists());
    supervisor.supervise();
    assert!(running().is_empty());
}

/// The generated definitions against this Mac's launchd and the pinned packages. Needs a login session and
/// `ORBIT_TEST_DEVICE_TOOLS`: a global npm folder that holds both packages.
#[test]
#[ignore = "needs launchd, Homebrew's Node and the pinned npm packages"]
fn live_devices_run_the_pinned_tools_under_launchd() {
    let npm = PathBuf::from(std::env::var_os("ORBIT_TEST_DEVICE_TOOLS").unwrap());
    let tools = job::find(
        Path::new("/opt/homebrew/opt/node/bin/node"),
        Some(&npm),
        &Desired::default(),
    )
    .unwrap();
    let mac = Mac::new();
    let user = mac.primary().unwrap();
    let run = |job: &Job| {
        job.apply(&user.home, user.uid, |args| {
            job::launchctl(args).map(|(code, _)| code)
        })
    };
    let services = || {
        job::LABELS.map(|label| {
            let service = format!("gui/{}/{label}", user.uid);
            let (code, text) = job::launchctl(&["print", &service]).unwrap();
            (code == 0).then(|| orbit_agent_tools::agent_install::launchd::parse_print(&text))
        })
    };
    assert_eq!(
        services(),
        [None, None],
        "the device tools already run here"
    );
    let engine_port = free_port().unwrap();
    run(&Job::Start { tools, engine_port }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let live = loop {
        match probe(&services(), engine_port, &user) {
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            result => break result.map(|_| ()),
        }
    };
    run(&Job::Stop).unwrap();
    assert_eq!(live, Ok(()));
    assert_eq!(services(), [None, None]);
    assert!(job::daemon(&user.home, user.uid).is_none());
}

/// The three ways this Mac reports its state, over one supervisor.
struct Reports {
    ctx: context::MacContext,
    cached: Mutex<NodeState>,
}

impl Reports {
    fn new(supervisor: &Arc<Supervisor>) -> Self {
        let mut ctx = context::tests::ctx();
        ctx.node = "mini".into();
        ctx.devices = Arc::clone(supervisor);
        // Skips the package manager scans. The full report keeps its real builder.
        ctx.awaiting_fixed_path = true;
        let cached = Mutex::new(ctx.fast_baseline_node_state());
        Self { ctx, cached }
    }

    #[track_caller]
    fn expect(&self, devices: serde_json::Value) {
        let mut cached = self.cached.lock().unwrap();
        self.ctx.refresh_network_state(&mut cached);
        for report in [
            self.ctx.fast_baseline_node_state(),
            self.ctx.build_node_state(),
            cached.clone(),
        ] {
            assert_eq!(report.device_settings, self.ctx.devices.digest());
            let report = serde_json::to_value(report).unwrap();
            assert_eq!(report["devices"], devices);
            assert!(!report.to_string().contains(SECRET));
        }
        let local = serde_json::to_string(&self.ctx.devices.snapshot()).unwrap();
        assert!(!local.contains(SECRET));
    }
}

#[test]
fn devices_reports_follow_login_health_and_each_sdk() {
    let mac = Mac::new();
    let supervisor = mac.supervisor();
    let reports = Reports::new(&supervisor);
    let starting = json!({"ios": "starting", "android": "starting"});
    let ready = json!({"ios": "ready", "android": "ready"});
    reports.expect(serde_json::Value::Null);

    mac.state().console = LOGIN_WINDOW;
    supervisor.converge(order(true)).unwrap();
    supervisor.supervise();
    reports.expect(starting.clone());
    assert!(detail(&supervisor).contains("log in"));

    mac.state().console = mac.uid;
    supervisor.supervise();
    reports.expect(ready.clone());

    // Either service failing its probe withdraws both platforms at once and recovers on the next good answer.
    for (label, part) in [(job::ENGINE, "engine"), (job::DRIVER, "driver")] {
        mac.answer(label, 503);
        mac.pass(&supervisor, 5);
        reports.expect(starting.clone());
        assert!(detail(&supervisor).contains(part));
        assert_eq!(endpoints(&supervisor), None);
        mac.answer(label, 200);
        mac.pass(&supervisor, 5);
        reports.expect(ready.clone());
    }

    // A missing SDK marks its own platform. The services keep running and it recovers without an order.
    let starts = mac.state().starts.len();
    mac.state().xcode = false;
    mac.pass(&supervisor, 30);
    reports.expect(json!({"ios": "xcode_missing", "android": "ready"}));
    assert!(endpoints(&supervisor).is_some());
    mac.state().xcode = true;
    mac.android(false);
    mac.pass(&supervisor, 30);
    reports.expect(json!({"ios": "ready", "android": "android_sdk_missing"}));
    mac.android(true);
    mac.pass(&supervisor, 30);
    reports.expect(ready.clone());
    assert_eq!(mac.state().starts.len(), starts);

    // Services that stay unhealthy start again with a new port and bearer.
    let before = endpoints(&supervisor).unwrap();
    mac.answer(job::ENGINE, 503);
    mac.pass(&supervisor, 5);
    mac.pass(&supervisor, 59);
    assert_eq!(mac.state().starts.len(), starts);
    mac.pass(&supervisor, 1);
    assert_eq!(mac.state().starts.len(), starts + 2);
    reports.expect(ready);
    assert_ne!(endpoints(&supervisor).unwrap(), before);

    supervisor.converge(order(false)).unwrap();
    reports.expect(serde_json::Value::Null);
}

#[test]
fn devices_reports_withhold_a_stale_or_exposed_driver_credential() {
    let mac = Mac::new();
    let supervisor = mac.ready();
    let file = mac.devices_dir().join("daemon.json");
    let current = fs::read_to_string(&file).unwrap();

    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    supervisor.supervise();
    assert_eq!(
        (endpoints(&supervisor), statuses(&supervisor)),
        (None, STARTING)
    );
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    supervisor.supervise();
    assert!(endpoints(&supervisor).is_some());

    // The port still answers, but another process wrote the file.
    fs::write(&file, current.replace("\"pid\":101", "\"pid\":77")).unwrap();
    supervisor.supervise();
    assert_eq!(
        (endpoints(&supervisor), statuses(&supervisor)),
        (None, STARTING)
    );

    // Its successor's port and bearer replace the old ones.
    fs::write(&file, current.replace(SECRET, "synthetic-next")).unwrap();
    supervisor.supervise();
    let live = endpoints(&supervisor).unwrap();
    assert!(live.driver_token.starts_with("synthetic-next"));
}

#[test]
fn devices_lifecycle_order_reaches_the_supervisor_only_for_this_mac() {
    let mac = Mac::new();
    let supervisor = mac.supervisor();
    let mut ctx = context::tests::ctx();
    ctx.devices = Arc::clone(&supervisor);
    let dispatch = |ctx: &context::MacContext| -> ActionResult {
        orders::dispatch_order(ctx, action::DEVICES_CONVERGE, &json!(order(true)))
    };
    let refused = dispatch(&ctx);
    assert_eq!(refused.error_code.as_deref(), Some("validation.failed"));
    assert_eq!(supervisor.digest(), None);

    ctx.node = "mini".into();
    let applied = dispatch(&ctx);
    assert!(applied.ok, "{:?}", applied.error);
    let state: NodeState = serde_json::from_value(applied.output["state"].clone()).unwrap();
    assert_eq!(state.device_settings, Some(order(true).digest()));
    let capability = orbit_proto::DEVICES_CONVERGE_CAPABILITY;
    let offers = |state: &NodeState| state.extra_capabilities.iter().any(|c| c == capability);
    assert!(offers(&ctx.fast_baseline_node_state()));
    ctx.awaiting_fixed_path = true;
    assert!(!offers(&ctx.fast_baseline_node_state()));
}

/// The policy that a postponed update waits for is the Hub's own of this moment, over the message bus too. The kept one never stands
/// in for it.
#[tokio::test(flavor = "multi_thread")]
async fn devices_policy_is_the_hubs_answer_over_the_bus_or_none() {
    use crate::test_bus::Line;

    let mut line = Line::start().await;
    let dir = tempfile::tempdir().unwrap();
    let sync = Arc::new(MacSync::new(dir.path().display().to_string()));
    sync.set_managed(node_policy(true));
    let connected = Arc::new(AtomicBool::new(false));
    let host = Arc::new(LiveHost::new(
        None,
        Arc::clone(&sync),
        Arc::default(),
        Arc::clone(&connected),
        Arc::new(std::sync::RwLock::new(Some(line.uplink()))),
    ));
    let policy = async || {
        let host = Arc::clone(&host);
        tokio::task::spawn_blocking(move || host.policy())
            .await
            .unwrap()
    };
    let answer = |_: &[u8]| Ok(serde_json::to_vec(&node_policy(false)).unwrap());
    line.answer(orbit_proto::ask::MANAGED, answer).await;
    assert_eq!(policy().await, None, "the Mac is not connected");
    connected.store(true, Ordering::Relaxed);
    assert_eq!(policy().await, Some(node_policy(false)));
    line.silence();
    assert_eq!(policy().await, None, "the Hub does not answer");
}
