//! What this machine's Orbit Processes do, looked at once a minute and told to the Hub ([`orbit_proto::process_states`]).
//!
//! One look ([`look`]) asks systemd once on the machine and once in each Instance that is awake, and Docker once. An Instance that
//! sleeps is frozen or stopped: the look sees that from its cgroup and leaves it alone. What a look did not see is not known, so
//! it is neither reported nor shown. What each Process uses is read from its own cgroup ([`usage`]).
//!
//! Measured with systemd 259: 100 units on one machine take 0.3 s and a quarter of a second of processor time in all, and each
//! Instance that is awake takes 60 ms and 45 ms.
//!
//! The host exporter shows `orbit_process_up`, and from a ledger on disk ([`Ledger`]) `orbit_process_restarts_total`.

mod ledger;
mod units;
mod usage;

use std::{
    collections::BTreeMap,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use orbit_agent::Uplink;
use orbit_incus::{Local, LocalCommand};
use orbit_proto::ask;
use orbit_proto::process_states::{EVERY_SECS, Key, Observed, Reply, Report, State};
use tokio::sync::watch;
use uuid::Uuid;

use crate::executor::{
    firewall,
    processes::{self, docker},
    roles::Settings,
    schedules::runs::{self, Caller},
};
use ledger::Ledger;
use usage::Usage;

/// How long one place may take to answer, and the whole look.
const PLACE: Duration = Duration::from_secs(5);
const LOOK: Duration = Duration::from_secs(30);
/// How many Instances are asked at once.
const AT_ONCE: usize = 4;
/// The most that systemd may say of the units of one place: some 700 units.
const MAX_OUTPUT: usize = 256 * 1024;
/// How long the Hub may take to note a report.
const REPLY: Duration = Duration::from_secs(10);
/// The first pause before a report that the Hub did not take goes out again. It doubles, and the next look has the last word.
const RETRY: Duration = Duration::from_secs(1);

/// A Process, and what its count of restarts belongs to: it begins anew with another boot, container or cgroup.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    observed: Observed,
    life: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Look {
    at: DateTime<Utc>,
    seen: BTreeMap<Key, Seen>,
}

/// An Instance container that is awake.
#[derive(Debug, PartialEq, Eq)]
struct Guest {
    caller: Caller,
    life: String,
    /// Its cgroup.
    group: PathBuf,
}

/// The Instance containers under `cgroups` whose processes may run now. Reading this wakes nobody.
fn awake(settings: &Settings, cgroups: &Path, boot: &str) -> Vec<Guest> {
    let Ok(groups) = std::fs::read_dir(cgroups) else {
        return Vec::new();
    };
    let guest = |group: std::fs::DirEntry| {
        let caller = runs::caller(settings, group.file_name().to_str()?)?;
        let read = |file: &str| std::fs::read_to_string(group.path().join(file)).ok();
        let frozen = read("cgroup.freeze")?.trim() == "1"
            || read("cgroup.events")?
                .lines()
                .any(|line| line == "frozen 1");
        let inode = group.metadata().ok()?.ino();
        (!frozen).then(|| Guest {
            caller,
            life: format!("{boot}/{inode}"),
            group: group.path(),
        })
    };
    groups.flatten().filter_map(guest).collect()
}

fn ask_guest(prefix: &str, caller: &Caller, deadline: Instant) -> Result<String, String> {
    let argv = units::command(prefix);
    let command = LocalCommand {
        argv: &argv,
        uid: 0,
        gid: 0,
        cwd: "/",
        stdin: None,
        max_output: MAX_OUTPUT,
    };
    let deadline = deadline.min(Instant::now() + PLACE);
    let done = Local::default()
        .exec(&caller.project, &caller.container, &command, deadline)
        .map_err(|failure| failure.code.to_string())?;
    if done.code != 0 {
        return Err(format!("systemctl exited with {}", done.code));
    }
    String::from_utf8(done.stdout).map_err(|error| error.to_string())
}

fn ask_machine(prefix: &str) -> Result<String, String> {
    let argv = units::command(prefix);
    let mut command =
        orbit_command::BoundedCommand::from_argv(&argv, PLACE).ok_or("there is no command")?;
    command.output_limit(MAX_OUTPUT);
    let done = command.run().map_err(|error| error.to_string())?;
    if !done.success() {
        return Err(format!("systemctl exited with {:?}", done.code()));
    }
    String::from_utf8(done.stdout).map_err(|error| error.to_string())
}

fn list_docker(prefix: &str) -> Result<Vec<orbit_docker::ContainerRun>, String> {
    let labels = BTreeMap::from([(docker::MANAGED.to_owned(), "true".to_owned())]);
    orbit_docker::reconcile::within(PLACE, async |client| {
        let wanted = |name: &str| processes::process_of(prefix, name).is_some();
        client.runs(&labels, wanted).await
    })
    .map_err(|failure| failure.to_string())
}

/// The containers of a running daemon, and none of one that is stopped. `list` connects to the daemon, which would start it.
fn ask_docker(
    serves: impl FnOnce() -> std::io::Result<bool>,
    list: impl FnOnce() -> Result<Vec<orbit_docker::ContainerRun>, String>,
) -> Result<Vec<orbit_docker::ContainerRun>, String> {
    if !serves().map_err(|error| error.to_string())? {
        return Ok(Vec::new());
    }
    list()
}

/// What `run` is of Docker's own account. A container that an order changes now (`changing`) did not fail.
fn container(prefix: &str, run: &orbit_docker::ContainerRun, changing: &[u64]) -> Option<Seen> {
    let process = processes::process_of(prefix, &run.name)?;
    let failed = run.exit_code != 0 && !changing.contains(&process);
    let state = match run.status.as_str() {
        "running" => State::Running,
        "restarting" => State::Restarting,
        "created" | "exited" | "dead" if failed => State::Failed,
        "created" | "exited" | "dead" => State::Stopped,
        _ => return None,
    };
    // Docker has the year 1 for what never happened.
    let time = |text: &str| {
        let at = DateTime::parse_from_rfc3339(text).ok()?.to_utc();
        (at.timestamp() > 0).then_some(at)
    };
    let (started, ended) = (time(&run.started_at), time(&run.finished_at));
    let running = state == State::Running;
    Some(Seen {
        observed: Observed {
            process,
            instance: None,
            state,
            since: if running { started } else { ended },
            restarts: run.restarts,
            exit_code: if running || (ended.is_none() && run.exit_code == 0) {
                None
            } else {
                run.exit_code.try_into().ok()
            },
            cpu_millis: None,
            memory_bytes: None,
        },
        life: run.id.clone(),
    })
}

/// Adds what one place has. During a deploy a Process has a unit in both releases: the one that is up counts.
fn add(seen: &mut BTreeMap<Key, Seen>, found: impl IntoIterator<Item = Seen>) {
    for one in found {
        let up = |seen: &Seen| seen.observed.state == State::Running;
        match seen.entry(one.observed.key()) {
            std::collections::btree_map::Entry::Occupied(mut held) => {
                if up(&one) && !up(held.get()) {
                    held.insert(one);
                }
            }
            std::collections::btree_map::Entry::Vacant(free) => {
                free.insert(one);
            }
        }
    }
}

/// Looks at every Process of this machine. A place that does not answer in time is left out, and so is what is in it.
fn look(settings: &Settings, usage: &mut Usage) -> Look {
    let deadline = Instant::now() + LOOK;
    let (at, prefix) = (Utc::now(), settings.prefix.as_str());
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let boot = boot.trim();
    let mut seen = BTreeMap::new();
    match ask_machine(prefix) {
        Ok(text) => add(&mut seen, units::read(prefix, None, boot, &text)),
        Err(error) => tracing::warn!(%error, "could not look at the Processes of this machine"),
    }
    if docker::present() {
        let mut changing = processes::changing();
        let serves = || firewall::docker_serves(Path::new("/proc"), Instant::now() + PLACE);
        match ask_docker(serves, || list_docker(prefix)) {
            Ok(runs) => {
                changing.extend(processes::changing());
                let found = runs
                    .iter()
                    .filter_map(|run| container(prefix, run, &changing));
                add(&mut seen, found);
            }
            Err(error) => tracing::warn!(%error, "could not look at the Docker Processes"),
        }
    }
    let cgroups = Path::new("/sys/fs/cgroup");
    let guests = awake(settings, cgroups, boot);
    let (next, found) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE.min(guests.len()) {
            scope.spawn(|| {
                while let Some(guest) = guests.get(next.fetch_add(1, Ordering::Relaxed))
                    && Instant::now() < deadline
                {
                    let Caller {
                        instance_id,
                        container,
                        ..
                    } = &guest.caller;
                    match ask_guest(prefix, &guest.caller, deadline) {
                        Ok(text) => found
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .extend(units::read(prefix, Some(*instance_id), &guest.life, &text)),
                        // It may have fallen asleep or stopped just now.
                        Err(error) => {
                            tracing::debug!(%error, container, "could not look into an Instance");
                        }
                    }
                }
            });
        }
    });
    add(
        &mut seen,
        found.into_inner().unwrap_or_else(PoisonError::into_inner),
    );
    let mut look = Look { at, seen };
    usage.add(cgroups, prefix, &guests, &mut look, Instant::now());
    look
}

/// What the Hub was told, of which each report says only what changed.
#[derive(Debug)]
struct Told {
    run: Uuid,
    seq: u64,
    /// The last report that the Hub took, and what it holds since.
    held: Option<(u64, BTreeMap<Key, Observed>)>,
}

impl Told {
    fn new() -> Self {
        Self {
            run: Uuid::new_v4(),
            seq: 0,
            held: None,
        }
    }

    fn report(&mut self, look: &Look) -> Report {
        self.seq += 1;
        let before = self.held.as_ref().map(|(_, seen)| seen);
        let changed = look.seen.values().map(|seen| &seen.observed);
        let changed =
            changed.filter(|one| before.and_then(|seen| seen.get(&one.key())) != Some(one));
        let gone = before.into_iter().flat_map(BTreeMap::keys);
        Report {
            run: self.run,
            seq: self.seq,
            after: self.held.as_ref().map(|(seq, _)| *seq),
            looked_at: look.at,
            changed: changed.cloned().collect(),
            gone: gone
                .filter(|key| !look.seen.contains_key(key))
                .copied()
                .collect(),
        }
    }

    /// The Hub answered the last report, which was of `look`. Without what it continues, the next one has everything.
    fn answered(&mut self, look: &Look, ok: bool) {
        self.held = ok.then(|| {
            let seen = look.seen.iter();
            let seen = seen.map(|(key, seen)| (*key, seen.observed.clone()));
            (self.seq, seen.collect())
        });
    }

    async fn tell(&mut self, uplink: &Uplink, look: &Look) -> Result<(), String> {
        // Once with what changed, and with everything when the Hub asks for it.
        for _ in 0..2 {
            let report = serde_json::to_vec(&self.report(look)).map_err(|e| e.to_string())?;
            let reply = uplink.ask(ask::PROCESS_STATES, report, REPLY).await;
            let reply = reply.map_err(|error| error.to_string())?;
            let Reply { ok } = serde_json::from_slice(&reply).map_err(|e| e.to_string())?;
            self.answered(look, ok);
            if ok {
                return Ok(());
            }
        }
        Err("the Hub did not take the whole report".into())
    }
}

/// Where the ledger and what the exporter shows are.
#[derive(Debug, Clone)]
struct Files {
    ledger: PathBuf,
    shown: PathBuf,
}

impl Files {
    fn of(settings: &Settings) -> Self {
        let shown = format!("{}-processes.prom", settings.prefix);
        Self {
            ledger: Path::new(&settings.state).join("process-restarts.json"),
            shown: Path::new(crate::site_metrics::DIRECTORY).join(shown),
        }
    }

    /// Counts what `look` saw and shows it, where there is an exporter.
    fn record(&self, ledger: &mut Ledger, look: &Look) -> std::io::Result<()> {
        let now = look.at.timestamp();
        // First what was counted: shown and then forgotten, it would count again.
        if ledger.count(look, now) {
            ledger.store(&self.ledger)?;
        }
        if !self.shown.parent().is_some_and(Path::is_dir) {
            return Ok(());
        }
        let shown = ledger.render(look, now);
        if shown.is_empty() {
            return self.withdraw();
        }
        // Also when nothing changed: the time of the file is when the agent looked.
        orbit_atomic_file::publish_file(&self.shown, shown.as_bytes(), 0o644)
    }

    fn withdraw(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.shown) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

/// Shows nothing while nobody looks. The ledger stays.
pub fn withdraw(settings: &Settings) {
    if let Err(error) = Files::of(settings).withdraw() {
        tracing::warn!(%error, "could not withdraw the Process metrics");
    }
}

/// Looks once a minute, and tells the Hub what changed, or everything once the node is connected again. `connected` is the node's
/// connection with the Hub at its other end: another Hub knows nothing of what this one was told.
pub async fn run(uplink: Uplink, settings: Settings, connected: watch::Receiver<(u64, bool)>) {
    withdraw(&settings);
    let files = Files::of(&settings);
    let usage = Mutex::new(Usage::default());
    let look = move || {
        let mut usage = usage.lock().unwrap_or_else(PoisonError::into_inner);
        look(&settings, &mut usage)
    };
    run_with(uplink, files, connected, look).await;
}

async fn run_with(
    uplink: Uplink,
    files: Files,
    mut connected: watch::Receiver<(u64, bool)>,
    look: impl Fn() -> Look + Send + Sync + 'static,
) {
    let look = std::sync::Arc::new(look);
    let mut interval = tokio::time::interval(Duration::from_secs(EVERY_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut told = Told::new();
    let mut ledger = None;
    let (mut last, mut connection) = (None, None);
    // When the last look goes out again, and the pause after that.
    let (mut retry, mut pause) = (None, RETRY);
    loop {
        let looked = tokio::select! {
            _ = interval.tick() => true,
            changed = connected.changed() => {
                if changed.is_err() {
                    return;
                }
                false
            }
            () = async {
                match retry {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => false,
        };
        if looked {
            let (look, files, held) = (look.clone(), files.clone(), ledger.take());
            let done = tokio::task::spawn_blocking(move || {
                let mut ledger = held.unwrap_or_else(|| Ledger::stored(&files.ledger));
                let look = look();
                if let Err(error) = files.record(&mut ledger, &look) {
                    tracing::warn!(%error, "could not record the restarts of Processes");
                }
                (ledger, look)
            });
            match done.await {
                Ok((kept, look)) => (ledger, last) = (Some(kept), Some(look)),
                Err(error) => {
                    tracing::warn!(%error, "could not look at the Processes");
                    continue;
                }
            }
        }
        let (now, up) = *connected.borrow_and_update();
        let again = connection != Some(now);
        // Whatever it was, what goes out now is the newest. Without a connection nothing does, and the next one gets everything.
        let retries = retry.is_some_and(|at| at <= tokio::time::Instant::now());
        if !up {
            retry = None;
            continue;
        }
        if !(looked || again || retries) {
            continue;
        }
        retry = None;
        if again {
            told.held = None;
            pause = RETRY;
        }
        if let Some(look) = &last {
            connection = Some(now);
            tokio::select! {
                biased;
                // The answer is lost with the connection. The next one gets everything, without waiting for it.
                changed = connected.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    connected.mark_changed();
                }
                told = told.tell(&uplink, look) => match told {
                    Ok(()) => pause = RETRY,
                    // As while the Hub starts.
                    Err(error) => {
                        tracing::debug!(%error, again_in = ?pause, "the Hub did not take the states of the Processes");
                        retry = Some(tokio::time::Instant::now() + pause);
                        pause = (pause * 2).min(Duration::from_secs(EVERY_SECS));
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod tests;
