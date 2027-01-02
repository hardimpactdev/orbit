//! The device tools of a Mac with Simulators on: Homebrew's Node, the engine that serves simulators and emulators, and
//! the driver that controls them for agents.
//!
//! The Orbit Agent installs them at their pins and runs both as LaunchAgents of the `primary_user`, only while that
//! account owns the console. The switch is apart from Screen's: neither reads or changes the other's state. The order
//! ([`Supervisor::converge`]) only saves the intent and stops what it turned off. One supervisor
//! ([`Supervisor::run`]) does the rest and keeps retrying, so a Mac recovers without another order.
//!
//! Both tools listen on loopback only. The [`relay`] is the one way to them from another node.
mod host;
mod job;
mod relay;
#[cfg(test)]
pub(super) mod tests;

use std::{
    fmt, fs,
    io::{self, Read as _, Write as _},
    net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use orbit_agent_tools::agent_install::launchd::Service;
use orbit_proto::{
    ActionError, device_relay,
    host_link::{DevicesOrder, Identity},
    state::{DevicePlatformStatus as Status, NodeDevices},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Notify, watch};
use zeroize::Zeroizing;

use super::{orders::ToolOrderParams, sync::MacSync};
pub(super) use host::LiveHost;
use host::{Host, Sdks, User};
pub(crate) use job::user_main;
use job::{Desired, Job, Missing, Tools};
pub(super) use relay::Relay;

/// How often the supervisor looks at the console, the services and their health.
const INTERVAL: Duration = Duration::from_secs(5);
/// How long services may stay unhealthy before the supervisor starts them again on a new port.
const UNHEALTHY_LIMIT: Duration = Duration::from_secs(60);
/// The wait after a failed install or start. It doubles up to the maximum.
const RETRY_MIN: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(600);
/// How long an SDK check holds. Running `simctl` costs a process.
const SDK_CHECK: Duration = Duration::from_secs(30);
/// The wait before a postponed update asks the Hub for its policy again.
const POLICY_RETRY: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the next Agent run continues from.
#[derive(Serialize, Deserialize)]
struct Saved {
    order: DevicesOrder,
    /// Saved with the first order and moved by the Hub's Tool orders only.
    desired: Desired,
    /// A Node update the Hub ordered while the `primary_user` was away. It runs once after the login.
    node_update: bool,
    /// The user whose session may hold the services. Saved before they start and cleared after they stopped.
    owner: Option<u32>,
    running: Option<Running>,
}

#[derive(Serialize, Deserialize)]
struct Running {
    tools: Tools,
    engine_port: u16,
}

/// The healthy services of this Mac, on loopback. For the Agent's own device relay only: never report, log or save it.
#[derive(Clone, PartialEq, Eq)]
struct Endpoints {
    engine: SocketAddrV4,
    driver: SocketAddrV4,
    /// The driver's bearer.
    driver_token: Zeroizing<String>,
    /// The engine's and the driver's process. launchd starts a crashed one again on the same port, and what was open on
    /// the earlier one ended with it.
    processes: [u32; 2],
}

impl fmt::Debug for Endpoints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoints")
            .field("engine", &self.engine)
            .field("driver", &self.driver)
            .finish_non_exhaustive()
    }
}

/// Whose tokens the device relay accepts, while Simulators are on. A connection lasts as long as the grant it was admitted
/// under, and no token that may be older than a grant counts for it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Access {
    identity: Identity,
    since: SystemTime,
    /// Since when agents are allowed too.
    agents_since: Option<SystemTime>,
}

impl Access {
    /// What `order` grants, with the start of each grant that `before` already held.
    fn of(order: &DevicesOrder, before: Option<&Self>) -> Option<Self> {
        let identity = order.identity.clone().filter(|_| order.settings.enabled)?;
        let before = before.filter(|before| before.identity == identity);
        let now = SystemTime::now();
        Some(Self {
            identity,
            since: before.map_or(now, |before| before.since),
            agents_since: order
                .settings
                .allow_agents
                .then(|| before.and_then(|before| before.agents_since).unwrap_or(now)),
        })
    }
}

/// What this Mac shows about its devices. `detail` stays on the Mac: Orbit.app and the log show it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Snapshot {
    enabled: bool,
    #[serde(flatten)]
    platforms: NodeDevices,
    /// Why the platforms are still starting.
    detail: Option<String>,
    /// The applied order.
    #[serde(skip)]
    digest: Option<String>,
}

#[derive(Default)]
struct Progress {
    /// When a failed install or start runs again, and the wait that led there.
    retry: Option<(Instant, Duration)>,
    unhealthy_since: Option<Instant>,
    sdks: Option<(Instant, Sdks)>,
    /// When a postponed update may ask the Hub again.
    ask_policy_at: Option<Instant>,
}

impl Progress {
    fn failed(&mut self, now: Instant) {
        let wait = self
            .retry
            .map_or(RETRY_MIN, |(_, wait)| (wait * 2).min(RETRY_MAX));
        self.retry = Some((now + wait, wait));
    }

    fn waits(&self, now: Instant) -> bool {
        self.retry.is_some_and(|(at, _)| now < at)
    }

    fn unhealthy(&self, now: Instant) -> bool {
        self.unhealthy_since
            .is_some_and(|since| now.duration_since(since) >= UNHEALTHY_LIMIT)
    }
}

pub(crate) struct Supervisor {
    node: String,
    path: PathBuf,
    host: Box<dyn Host>,
    /// Held while the saved intent or the services change, never during an install, so an off order does not wait for one.
    progress: Mutex<Progress>,
    snapshot: watch::Sender<Snapshot>,
    endpoints: watch::Sender<Option<Endpoints>>,
    access: watch::Sender<Option<Access>>,
    /// Publishes the node state.
    changed: Arc<Notify>,
    wake: Notify,
    sync: Arc<MacSync>,
}

impl Supervisor {
    /// `changed` publishes a platform change at once.
    pub(super) fn new(
        dir: &Path,
        node: &str,
        sync: Arc<MacSync>,
        changed: Arc<Notify>,
        host: LiveHost,
    ) -> Self {
        Self::with_host(dir, node, sync, changed, Box::new(host))
    }

    fn with_host(
        dir: &Path,
        node: &str,
        sync: Arc<MacSync>,
        changed: Arc<Notify>,
        host: Box<dyn Host>,
    ) -> Self {
        Self {
            node: node.into(),
            path: dir.join("devices.json"),
            host,
            progress: Mutex::default(),
            snapshot: watch::Sender::default(),
            endpoints: watch::Sender::default(),
            access: watch::Sender::default(),
            changed,
            wake: Notify::new(),
            sync,
        }
    }

    /// One without orders, for tests of other parts.
    #[cfg(test)]
    pub(super) fn unused() -> Arc<Self> {
        let dir = Path::new("/nonexistent/orbit-devices");
        let sync = Arc::new(MacSync::new(dir.display().to_string()));
        let host = LiveHost::new(
            None,
            Arc::clone(&sync),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        );
        Arc::new(Self::new(dir, "mac", sync, Arc::default(), host))
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        self.snapshot.borrow().clone()
    }

    /// Each platform's status, or none while Simulators are off.
    pub(super) fn platforms(&self) -> Option<NodeDevices> {
        let snapshot = self.snapshot.borrow();
        snapshot.enabled.then_some(snapshot.platforms)
    }

    /// The digest of the order this Mac applied.
    pub(super) fn digest(&self) -> Option<String> {
        self.snapshot.borrow().digest.clone()
    }

    /// The services' addresses and the driver's bearer while both are healthy. Gone as soon as they stop, restart or
    /// fail a probe.
    fn endpoints(&self) -> watch::Receiver<Option<Endpoints>> {
        self.endpoints.subscribe()
    }

    /// Whose tokens the relay accepts now. `None` while Simulators are off or the order is unusable.
    fn access(&self) -> watch::Receiver<Option<Access>> {
        self.access.subscribe()
    }

    /// Supervises until dropped.
    pub(super) async fn run(self: Arc<Self>) {
        let mut tick = tokio::time::interval(INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                () = self.wake.notified() => {}
            }
            let this = Arc::clone(&self);
            if let Err(err) = tokio::task::spawn_blocking(move || this.supervise()).await {
                tracing::warn!(%err, "device tool supervision stopped; trying again");
            }
        }
    }

    /// Applies the Hub's order: saves it and stops the services it turned off. [`Self::run`] installs and starts them.
    pub(super) fn converge(&self, order: DevicesOrder) -> io::Result<()> {
        if !order.is_for(&self.node) {
            return Err(io::Error::other("missing or inconsistent device identity"));
        }
        let mut progress = self.progress();
        self.settle(&mut progress, Some(order))?;
        self.wake.notify_one();
        Ok(())
    }

    /// Follows the versions of the Hub's Tool orders, so supervision never puts an earlier one back.
    pub(super) fn follow<'a>(
        &self,
        tools: impl IntoIterator<Item = &'a ToolOrderParams>,
    ) -> io::Result<()> {
        let mut progress = self.progress();
        let Some(mut saved) = self.load()? else {
            return Ok(());
        };
        let before = saved.desired.clone();
        for tool in tools {
            let version = tool.desired_version.as_deref();
            saved.desired.follow(&tool.manager, &tool.package, version);
        }
        if saved.desired != before {
            self.save(&saved)?;
            *progress = Progress::default();
        }
        Ok(())
    }

    /// Writes one Tool of the Hub's device order, or nothing while the `primary_user` may not run the device tools. The
    /// supervisor installs it once they may. The caller holds the Mac's mutation lock.
    ///
    /// A failure keeps its code alone. The rest is the package manager's output, which can hold a registry credential,
    /// and a receipt carries it to the journal and the Hub.
    pub(super) fn write(&self, tool: &ToolOrderParams) -> Option<Result<Value, ActionError>> {
        self.may_write().then(|| {
            self.host.write(tool).map_err(|err| {
                let (manager, package) = (&tool.manager, &tool.package);
                let text = format!("could not install or update {manager} package {package}");
                ActionError::coded(err.code(), text)
            })
        })
    }

    /// Keeps an update of Node that [`Self::write`] refused for the next login. The npm packages follow their versions.
    pub(super) fn postpone_update(&self, tool: &ToolOrderParams) -> io::Result<()> {
        let _progress = self.progress();
        let node = Missing::node();
        match self.load()? {
            Some(mut saved)
                if (tool.manager.as_str(), tool.package.as_str())
                    == (node.manager, node.package)
                    && saved.order.settings.enabled =>
            {
                saved.node_update = true;
                self.save(&saved)
            }
            _ => Ok(()),
        }
    }

    /// Runs a postponed update of Node once the Hub confirms that it still manages an unpinned one: a pin may have come
    /// while this Mac was off or disconnected. Until the Hub answers, the services run on the installed Node. A failed
    /// update is left to the next maintenance, so it never keeps the devices down either.
    fn update_node(&self) -> io::Result<()> {
        let due = |saved: &Saved| saved.node_update && self.session(&saved.order).is_some();
        let now = self.host.now();
        if !self.load()?.as_ref().is_some_and(due)
            || self.progress().ask_policy_at.is_some_and(|at| now < at)
        {
            return Ok(());
        }
        // Never wait here: another upgrade can hold the lock for an hour, and only this pass stops the services when the
        // console changes. The update stays postponed until a later pass.
        let writes = self.sync.mutation_lock();
        let Ok(_writing) = writes.try_lock() else {
            return Ok(());
        };
        let Some(policy) = self.host.policy() else {
            self.progress().ask_policy_at = Some(now + POLICY_RETRY);
            return Ok(());
        };
        let node = Missing::node();
        let allowed = policy.tools.iter().any(|t| {
            !t.pinned && (t.manager.as_str(), t.package.as_str()) == (node.manager, node.package)
        });
        {
            let mut progress = self.progress();
            progress.ask_policy_at = None;
            let Some(mut saved) = self.load()?.filter(due) else {
                return Ok(());
            };
            if allowed {
                self.stop(&mut saved)?;
            }
            saved.node_update = false;
            self.save(&saved)?;
        }
        if !allowed {
            return Ok(());
        }
        self.starting(format!("updating {}", node.package));
        if let Some(Err(err)) = self.write(&node.order()) {
            tracing::warn!(code = err.code(), "could not run the postponed Node update");
        }
        Ok(())
    }

    /// Whether Simulators are on and the `primary_user` owns the console. Every install for the devices asks this first.
    fn may_write(&self) -> bool {
        let _progress = self.progress();
        matches!(self.load(), Ok(Some(saved)) if self.session(&saved.order).is_some())
    }

    /// The `primary_user` while `order` turns Simulators on and that account owns the console.
    fn session(&self, order: &DevicesOrder) -> Option<User> {
        self.host
            .primary()
            .filter(|user| order.settings.enabled && self.host.console() == Some(user.uid))
    }

    /// Stops the services and forgets the order, for a Mac that leaves its fleet. After a failure the order stays, so the
    /// supervisor keeps both services under control until the next try.
    pub(super) fn retire(&self) -> io::Result<()> {
        let _progress = self.progress();
        self.clear();
        let owner = match self.load() {
            Ok(saved) => saved.and_then(|saved| saved.owner),
            // Without a usable record the services may still run.
            Err(_) => self.host.primary().map(|user| user.uid),
        };
        if let Some(owner) = owner {
            self.host.execute(owner, &Job::Stop)?;
        }
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load(&self) -> io::Result<Option<Saved>> {
        match fs::read(&self.path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn save(&self, saved: &Saved) -> io::Result<()> {
        orbit_atomic_file::publish_file(&self.path, &serde_json::to_vec(saved)?, 0o600)
    }

    fn update(&self, edit: impl FnOnce(&mut Snapshot)) {
        let mut publish = false;
        let modified = self.snapshot.send_if_modified(|old| {
            let mut next = old.clone();
            edit(&mut next);
            if *old == next {
                return false;
            }
            publish = (old.enabled, old.platforms, &old.digest)
                != (next.enabled, next.platforms, &next.digest);
            *old = next;
            true
        });
        if modified {
            if publish {
                self.changed.notify_one();
            }
            self.sync.notify_ui();
        }
    }

    /// Withdraws the services from every reader. While Simulators are on, both platforms are starting because of `detail`.
    fn starting(&self, detail: impl Into<String>) {
        self.endpoints.send_replace(None);
        let detail = detail.into();
        self.update(|snapshot| {
            if !snapshot.enabled {
                return;
            }
            if snapshot.detail.as_ref() != Some(&detail) {
                tracing::info!(%detail, "device tools are starting");
            }
            snapshot.platforms = NodeDevices {
                ios: Some(Status::Starting),
                android: Some(Status::Starting),
            };
            snapshot.detail = Some(detail);
        });
    }

    fn clear(&self) {
        self.access.send_replace(None);
        self.endpoints.send_replace(None);
        self.update(|snapshot| *snapshot = Snapshot::default());
    }

    /// Stops the services of `saved`, if any session may hold them.
    fn stop(&self, saved: &mut Saved) -> io::Result<()> {
        let Some(owner) = saved.owner else {
            return Ok(());
        };
        self.starting("stopping the device tools");
        self.host.execute(owner, &Job::Stop)?;
        saved.owner = None;
        saved.running = None;
        self.save(saved)
    }

    /// Saves a new order and stops services that may not run now. Answers the state to go on from while the
    /// `primary_user` owns the console of a Mac with Simulators on.
    fn settle(
        &self,
        progress: &mut Progress,
        order: Option<DevicesOrder>,
    ) -> io::Result<Option<(Saved, User)>> {
        let mut saved = match (self.load(), order) {
            (Ok(Some(saved)), None) => saved,
            (Ok(Some(mut saved)), Some(order)) => {
                if saved.order != order {
                    // Without Simulators nothing here updates Node.
                    saved.node_update &= order.settings.enabled;
                    saved.order = order;
                    self.save(&saved)?;
                    *progress = Progress::default();
                }
                saved
            }
            // Without a record the services of an earlier one may still run.
            (_, Some(order)) => {
                let saved = Saved {
                    order,
                    desired: Desired::default(),
                    node_update: false,
                    owner: self.host.primary().map(|user| user.uid),
                    running: None,
                };
                self.save(&saved)?;
                *progress = Progress::default();
                saved
            }
            // The Hub sends the order again once the Mac reports none.
            (unusable, None) => {
                self.clear();
                return unusable.map(|_| None);
            }
        };
        // Before anything stops: the relay ends what the order no longer allows at once.
        self.access.send_if_modified(|access| {
            let next = Access::of(&saved.order, access.as_ref());
            let changed = *access != next;
            *access = next;
            changed
        });
        let enabled = saved.order.settings.enabled;
        let user = self.session(&saved.order);
        if saved.owner != user.as_ref().map(|user| user.uid) {
            self.stop(&mut saved)?;
        }
        let digest = saved.order.digest();
        if !enabled {
            self.endpoints.send_replace(None);
            self.update(|snapshot| {
                *snapshot = Snapshot {
                    digest: Some(digest),
                    ..Snapshot::default()
                };
            });
            return Ok(None);
        }
        self.update(|snapshot| {
            if !snapshot.enabled {
                snapshot.enabled = true;
                snapshot.platforms = NodeDevices {
                    ios: Some(Status::Starting),
                    android: Some(Status::Starting),
                };
            }
            snapshot.digest = Some(digest);
        });
        let Some(user) = user else {
            *progress = Progress::default();
            self.starting("waiting for the Mac's Orbit user to log in");
            return Ok(None);
        };
        Ok(Some((saved, user)))
    }

    /// One pass: installs what is missing in order, then starts and probes the services.
    fn supervise(&self) {
        if let Err(err) = self.update_node() {
            tracing::warn!(%err, "could not prepare the postponed Node update");
        }
        let mut installed = None;
        loop {
            let tool = match self.step() {
                Ok(None) => return,
                Ok(Some(missing)) => missing,
                Err(err) => {
                    tracing::warn!(%err, "could not supervise the device tools");
                    return;
                }
            };
            let result = if installed.as_ref() == Some(&tool) {
                Err("tool.installed_version_mismatch".to_owned())
            } else {
                let writes = self.sync.mutation_lock();
                // A write that began since the step. The next pass looks again.
                let Ok(_writing) = writes.try_lock() else {
                    return;
                };
                match self.write(&tool.order()) {
                    None => continue,
                    Some(result) => result.map_err(|err| err.code().to_owned()),
                }
            };
            if let Err(code) = result {
                tracing::warn!(package = tool.package, %code, "could not install a device tool");
                self.progress().failed(self.host.now());
                self.starting(format!("could not install {}; trying again", tool.package));
                return;
            }
            installed = Some(tool);
        }
    }

    /// Moves the services one step on, or answers the Tool to install first. The saved intent is read again on every
    /// step, so an order that arrives during an install takes effect right after it.
    fn step(&self) -> io::Result<Option<Missing>> {
        let mut progress = self.progress();
        let Some((mut saved, user)) = self.settle(&mut progress, None)? else {
            return Ok(None);
        };
        let now = self.host.now();
        // While another package write runs, what is on disk may be incomplete.
        let writes = self.sync.mutation_lock();
        let found = writes
            .try_lock()
            .ok()
            .map(|_idle| self.host.tools(&saved.desired));
        let tools = match (found, &saved.running) {
            (Some(Ok(tools)), _) => {
                // Without an owner the wait is for an install, which the Hub's own Tool order may have done meanwhile.
                if saved.owner.is_none() {
                    progress.retry = None;
                }
                tools
            }
            // Judge a running pair by its health until the write ended.
            (None, Some(running)) => running.tools.clone(),
            (None, None) => {
                self.starting("waiting for another package install");
                return Ok(None);
            }
            (Some(Err(tool)), _) => {
                // Nothing runs while its files are replaced.
                self.stop(&mut saved)?;
                if progress.waits(now) {
                    return Ok(None);
                }
                self.starting(format!("installing {}", tool.package));
                return Ok(Some(tool));
            }
        };
        let mut services = self.services(&user)?;
        let runs = saved
            .running
            .as_ref()
            .is_some_and(|running| running.tools == tools)
            && services.iter().all(Option::is_some)
            && !progress.unhealthy(now);
        if !runs {
            if progress.waits(now) {
                return Ok(None);
            }
            self.starting("starting the device tools");
            // An Agent that stops here starts them again, which first stops what this start left.
            saved.owner = Some(user.uid);
            saved.running = None;
            self.save(&saved)?;
            let started = self.host.engine_port().and_then(|engine_port| {
                let job = Job::Start {
                    tools: tools.clone(),
                    engine_port,
                };
                self.host.execute(user.uid, &job)?;
                Ok(engine_port)
            });
            match started {
                Ok(engine_port) => saved.running = Some(Running { tools, engine_port }),
                Err(err) => {
                    progress.failed(now);
                    self.starting("could not start the device tools; trying again");
                    return Err(err);
                }
            }
            self.save(&saved)?;
            progress.unhealthy_since = Some(now);
            services = self.services(&user)?;
        }
        let Some(running) = &saved.running else {
            return Ok(None);
        };
        match probe(&services, running.engine_port, &user) {
            Ok(endpoints) => {
                progress.retry = None;
                progress.unhealthy_since = None;
                self.ready(self.sdks(&mut progress, &user, now), endpoints);
            }
            Err(detail) => {
                progress.unhealthy_since.get_or_insert(now);
                self.starting(detail);
            }
        }
        Ok(None)
    }

    fn services(&self, user: &User) -> io::Result<[Option<Service>; 2]> {
        self.host
            .services(user.uid)
            .inspect_err(|_| self.starting("waiting for launchd to answer"))
    }

    fn sdks(&self, progress: &mut Progress, user: &User, now: Instant) -> Sdks {
        if let Some((at, sdks)) = progress.sdks
            && now.duration_since(at) < SDK_CHECK
        {
            return sdks;
        }
        let sdks = self.host.sdks(user);
        progress.sdks = Some((now, sdks));
        sdks
    }

    /// Each platform needs its own SDK, so a missing one leaves the other usable.
    fn ready(&self, sdks: Sdks, endpoints: Endpoints) {
        self.endpoints.send_if_modified(|old| {
            let changed = old.as_ref() != Some(&endpoints);
            if changed {
                *old = Some(endpoints);
            }
            changed
        });
        let status = |usable, missing| Some(if usable { Status::Ready } else { missing });
        self.update(|snapshot| {
            snapshot.platforms = NodeDevices {
                ios: status(sdks.xcode, Status::XcodeMissing),
                android: status(sdks.android, Status::AndroidSdkMissing),
            };
            snapshot.detail = None;
        });
    }
}

/// A loopback port nobody uses now. If another process takes it first, the engine stays unhealthy and gets a new one.
fn free_port() -> io::Result<u16> {
    Ok(free_listener()?.local_addr()?.port())
}

/// Listens on a free loopback port that is not the device relay's.
fn free_listener() -> io::Result<TcpListener> {
    loop {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        if listener.local_addr()?.port() != device_relay::PORT {
            return Ok(listener);
        }
    }
}

/// The services' endpoints when both processes run and answer, or what they still lack.
fn probe(
    services: &[Option<Service>; 2],
    engine_port: u16,
    user: &User,
) -> Result<Endpoints, &'static str> {
    let [engine, driver] = services.each_ref().map(|service| {
        service
            .as_ref()
            .filter(|service| service.running())
            .and_then(|service| service.pid)
    });
    let Some(engine) = engine.filter(|_| answers(engine_port, "/readyz")) else {
        return Err("waiting for the device engine to answer");
    };
    let waiting = "waiting for the device driver to answer";
    // A file of an earlier process names another pid, so its port and bearer never pass for current.
    let daemon = job::daemon(&user.home, user.uid)
        .filter(|daemon| driver == Some(daemon.pid))
        .filter(|daemon| ![engine_port, device_relay::PORT].contains(&daemon.http_port))
        .ok_or(waiting)?;
    if !answers(daemon.http_port, "/health") {
        return Err(waiting);
    }
    let loopback = |port| SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    Ok(Endpoints {
        engine: loopback(engine_port),
        driver: loopback(daemon.http_port),
        driver_token: daemon.token,
        processes: [engine, daemon.pid],
    })
}

/// Whether `GET path` on a loopback port answers `200`.
fn answers(port: u16, path: &str) -> bool {
    let status = || -> io::Result<[u8; 12]> {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        let mut stream = TcpStream::connect_timeout(&address.into(), PROBE_TIMEOUT)?;
        stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
        stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes())?;
        let mut line = [0; 12];
        stream.read_exact(&mut line)?;
        Ok(line)
    };
    status().is_ok_and(|line| line.starts_with(b"HTTP/1.") && line.ends_with(b" 200"))
}
