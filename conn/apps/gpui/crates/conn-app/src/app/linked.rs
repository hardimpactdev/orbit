//! Linked environments: the thread list of every Orbit environment, as Conn lists them.
//!
//! Conn keeps one connection per registered Orbit server (Nodes are paired automatically, an
//! Instance's server once the user connected it) and merges their shells into one sidebar.
//! `ConnMacApp` does the same beside its primary connection: [`plan_linked_environments`] picks the
//! servers, [`EnvironmentSet`] connects them, and every environment's shell is merged into
//! `ConnMacApp::shell` (`conn_state::environments`). A thread remembers its environment, so opening
//! it subscribes on that environment's connection and its chat sends there too.
//!
//! Decided by Nick on 2026-11-23 ("same state in Conn for Mac as in the current Conn"); see
//! `docs/scope.md`, section "Linked environments".

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use conn_client::environments::{EnvironmentEvent, EnvironmentSet, EnvironmentTarget};
use conn_client::{
    ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig, StartOptions,
};
use conn_desktop::orbit::linked::{
    LINKED_PAIRING_RETRY_MS, LinkedPlanInput, plan_linked_environments,
};
use conn_desktop::orbit::{LinkedEnvironmentSettings, LinkedStore, ShellStamp};
use conn_state::ShellChange;
use conn_state::environments::{LinkedShellSnapshot, LinkedShells, Origins};
use gpui_kit::Context;

use super::ConnMacApp;
use crate::panels::terminal_target::{
    SessionKey, TerminalFolder, TerminalStart, TerminalTarget, runs_on_server,
};

/// How often a linked shell is written at most: the file is megabytes.
pub(super) const SHELL_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Orders the writes of linked shells: a later snapshot is never overwritten by an earlier one
/// that ran slowly, and the quit's write lands last.
static SHELL_SERIAL: AtomicU64 = AtomicU64::new(0);
/// The serial of the snapshot last written for each environment. Held while a file is written, so
/// two writes of one environment never interleave.
static SHELLS_WRITTEN: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// A linked shell captured for a write.
pub(super) struct ShellWrite {
    serial: u64,
    snapshot: LinkedShellSnapshot,
}

/// Writes the snapshots to `store`, skipping any that an environment's newer one has passed.
/// Blocks: run it off the main thread, or at quit.
pub(super) fn write_linked_shells(store: &LinkedStore, writes: Vec<ShellWrite>) {
    let mut written = SHELLS_WRITTEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let written = written.get_or_insert_with(HashMap::new);
    for ShellWrite { serial, snapshot } in writes {
        let environment = &snapshot.environment_id;
        if written.get(environment).is_some_and(|last| *last > serial) {
            continue;
        }
        match store.save_shell_json(environment, &snapshot) {
            Ok(()) => {
                written.insert(environment.clone(), serial);
            }
            Err(err) => eprintln!("linked environments: could not save a shell: {err}"),
        }
    }
}

/// What the app knows about the environments it lists beside its primary one.
/// How long after a change the work demand is worked out again, so a burst of updates reads the
/// stored subagents once.
const WORK_DEMAND_DELAY: Duration = Duration::from_millis(300);

/// How long a subagent click waits for its environment to connect: pairing through Orbit takes
/// seconds, waking a stopped Instance up to about a minute.
const PENDING_CHILD_TIMEOUT: Duration = Duration::from_secs(90);

/// The shortest gap between two batches of linked events on the main thread. An event that
/// arrives after a quiet spell applies at once; a flood waits out the rest of the gap, so all of
/// it drains into one batch that merges, syncs and redraws once. Under one 30 Hz frame, so a
/// streaming thread on screen still moves smoothly.
#[cfg(not(test))]
const LINKED_BATCH_INTERVAL: Duration = Duration::from_millis(30);
/// Tests apply every batch at once: their executor's timers wait on a clock only a test moves,
/// while the gap is measured on the wall clock, so a wait could hold a batch for good.
#[cfg(test)]
const LINKED_BATCH_INTERVAL: Duration = Duration::ZERO;

/// The wait before pairing an environment again after its first failed pairing. Each further
/// failure doubles it, up to [`PAIR_BACKOFF_CAP_MS`]. A manual retry (a subagent click, the
/// Settings switch), a new primary connection or a success starts over.
const PAIR_BACKOFF_BASE_MS: i64 = 30 * 1000;
/// The longest wait between two failed pairings of one environment.
const PAIR_BACKOFF_CAP_MS: i64 = 30 * 60 * 1000;

/// An environment whose pairing keeps failing: when it may be tried again, and what it last
/// said, so a repeated failure is not logged every time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PairFailure {
    /// Failed pairings in a row.
    attempts: u32,
    error: String,
    /// When the next pairing may start, in epoch milliseconds.
    retry_at_ms: i64,
}

/// How long a new primary connection holds the background linked connections at most, should
/// its shell never synchronize.
pub(super) const BACKGROUND_HOLD_LIMIT: Duration = Duration::from_secs(15);

/// How long to wait after the `attempts`-th failed pairing in a row.
fn pair_backoff_ms(attempts: u32) -> i64 {
    let doublings = attempts.saturating_sub(1).min(16);
    PAIR_BACKOFF_BASE_MS
        .saturating_mul(1_i64 << doublings)
        .min(PAIR_BACKOFF_CAP_MS)
}

impl PairFailure {
    /// Records one more failed pairing at `now_ms`. Returns the wait before the next one, and
    /// whether to log this failure: the first one, a new error, and then only every doubling, so
    /// an environment that keeps failing the same way logs a handful of lines, not one per try.
    fn record(&mut self, error: &str, now_ms: i64) -> (i64, bool) {
        self.attempts = self.attempts.saturating_add(1);
        let new_error = self.error != error;
        if new_error {
            error.clone_into(&mut self.error);
        }
        let wait = pair_backoff_ms(self.attempts);
        self.retry_at_ms = now_ms.saturating_add(wait);
        (wait, new_error || self.attempts.is_power_of_two())
    }
}

/// What a batch of linked events changed, gathered while it applies, so the batch catches up
/// once and only with what changed.
#[derive(Default)]
struct LinkedBatch {
    /// The shell changes, by environment.
    changes: Vec<(String, ShellChange)>,
    /// Something on screen changed beyond the thread list: the open thread's timeline, a
    /// subagent of a loaded projection, an environment's connection.
    shows: bool,
    /// A thread came, went or was renamed: thread link chips may read another title.
    titles_changed: bool,
    /// How many full merges had run when the batch started applying.
    full_merges_before: u64,
}

/// What a linked event pump serves: the primary connection and the [`EnvironmentSet`] it was
/// started for. A batch it holds across its wait applies only while both are still current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LinkedPumpOwner {
    connection_gen: u64,
    set_epoch: u64,
}

/// A subagent the user opened while its environment was not connected.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingChild {
    /// The environment's Orbit target id.
    environment: String,
    thread_id: String,
    /// What the notice and errors call the environment.
    label: String,
    /// The thread open when the user clicked; the child opens only while it still is.
    from_thread: Option<String>,
    generation: u64,
}

/// A held-session read `pair_linked` started. Dropping it, when the environment is no longer
/// wanted or the primary connection changes, stops the read and its polls; only the attempt still
/// held when the read ends may settle it.
#[derive(Debug)]
struct PendingPairing {
    attempt: u64,
    read: tokio::task::AbortHandle,
}

impl Drop for PendingPairing {
    fn drop(&mut self) {
        self.read.abort();
    }
}

/// A thread opened by an environment-qualified link or launch before its shell row arrives.
struct OpenedThread {
    id: String,
    /// None selects the primary connection.
    linked_environment: Option<String>,
}

/// What [`LinkedEnvironments::load`] read at launch, for a handover guest's `handover.log`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct LinkedLoadStats {
    pub(super) took: Duration,
    /// Snapshots listed.
    pub(super) count: usize,
    /// Bytes of every saved snapshot read.
    pub(super) bytes: usize,
}

/// How a primary connection's reset listed the saved linked shells (`handover.log`): the first
/// one checks the files the launch read and reads only what changed; a later one reads them all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LinkedReload {
    pub(super) took: Duration,
    /// Every file was read again.
    pub(super) full: bool,
    /// Unchanged files whose launch-read shells stayed.
    pub(super) kept: usize,
    /// Files read now: new or changed ones, or every one when `full`.
    pub(super) read: usize,
    /// Removed files whose shells went.
    pub(super) dropped: usize,
}

/// A snapshot file the launch read: its stamp then, and the environment it saves (`None` when
/// the file is unreadable).
struct SavedFile {
    stamp: ShellStamp,
    environment: Option<String>,
}

#[derive(Default)]
pub(super) struct LinkedEnvironments {
    shells: LinkedShells,
    /// The snapshot files [`Self::load`] listed `shells` from, while no primary connection has
    /// started since (without one no linked environment connects, so only the files can have
    /// changed). The first connection reads only the files that changed since.
    saved_files: Option<HashMap<PathBuf, SavedFile>>,
    load_stats: LinkedLoadStats,
    /// Where the snapshots and the user's choices live; none in tests and demo runs.
    store: Option<LinkedStore>,
    /// The user's choices: environments switched off, Instances chosen for linking.
    pub(super) settings: LinkedEnvironmentSettings,
    /// Connection state of each held environment, for Settings.
    pub(super) statuses: HashMap<String, ConnectionStatus>,
    /// When each known server was first missing from the Hub's list (`GONE_CONFIRM_MS`).
    missing_since_ms: HashMap<String, i64>,
    /// Environments whose live shell changed since it was last saved.
    dirty: HashSet<String>,
    /// When each environment's shell was last captured for a write.
    saved_at: HashMap<String, Instant>,
    /// A timer waits to save the dirty shells that are not due yet.
    save_armed: bool,
    origins: Origins,
    set: Option<EnvironmentSet>,
    /// Environments a held session is being read for, with the read ([`PendingPairing`]).
    pairing: HashMap<String, PendingPairing>,
    /// Counts the pairings started, so a read settles only its own attempt.
    pair_attempts: u64,
    pair_attempted_at_ms: HashMap<String, i64>,
    /// Environments whose last pairings failed, for their backoff ([`PairFailure`]).
    pair_failures: HashMap<String, PairFailure>,
    /// Environments whose active connection came from `pair_linked` and has not yet reached
    /// [`ConnectionStatus::Connected`]. If such a freshly-paired bearer is immediately rejected,
    /// we back off via [`PairFailure`] instead of re-pairing in a hot-loop.
    freshly_paired: HashSet<String>,
    /// Where each linked environment answers, for the chat's per-environment draft key.
    urls: HashMap<String, String>,
    opened_thread: Option<OpenedThread>,
    /// A subagent clicked while its environment was not connected: it opens once that
    /// environment connects (`open_remote_child`).
    pending_child: Option<PendingChild>,
    /// Counts `pending_child` clicks, so a timeout acts only on the click that set it.
    pending_child_gen: u64,
    /// The Orbit targets background work needs now: a remote subagent of an unsettled thread
    /// still at work there, or an unsettled thread of the user's there. With the pending click
    /// and the thread in view it is the planner's `demand` ([`ConnMacApp::linked_demand`]).
    work_demand: HashSet<String>,
    /// The subagent the user last opened from its parent, and when (`CONN_GPUI_PERF_LOG`): the
    /// log times its connection, first message and live stream from that click.
    child_click: Option<(String, Instant)>,
    child_first_logged: bool,
    /// A work demand refresh is running; `demand_dirty` asks for one more after it.
    demand_refreshing: bool,
    demand_dirty: bool,
    /// The General scratch project each linked environment made, by environment, before its shell
    /// lists it.
    opened_scratch: HashMap<String, String>,
    /// The environment the chat and right panel were last pointed at; `None` is the primary one.
    chat_env: Option<String>,
    /// The connection the chat was given for `chat_env`; `None` for the primary one, or while the
    /// machine a draft waits for has none.
    chat_connection: Option<Connection>,
    /// What each linked environment says it is (`EnvironmentMachineKind`), from its server config.
    machines: HashMap<String, String>,
    /// Each linked environment's provider and model catalog (`subscribeServerConfig`), which the
    /// composer offers while a thread of that environment is open.
    configs: HashMap<String, std::sync::Arc<conn_state::providers::ServerConfigState>>,
    /// Each linked environment's scratch workspace root, to tell its scratch projects.
    scratch_roots: HashMap<String, String>,
    /// What the primary environment says it is, for its rows when the list spans environments.
    primary_machine: Option<String>,
    /// How often the merged shell was rebuilt, for tests and the shell bench.
    merges: MergeCounts,
    /// How linked event batches caught up, for tests.
    batches: LinkedBatchCounts,
    /// What the thread link directory was last scanned from; `None` marks it stale
    /// ([`ConnMacApp::thread_directory_stale`]).
    directory: Option<DirectoryKey>,
    /// How often the thread link directory was scanned, for tests.
    directory_scans: u64,
    /// Counts the [`EnvironmentSet`]s made, so a pump of a replaced set stops.
    set_epoch: u64,
    /// While a new primary connection's shell has not synchronized, the linked environments no
    /// one looks at wait ([`ConnMacApp::hold_background_linked`]): the hold's number, `None` once
    /// released.
    background_hold: Option<u64>,
    /// Counts the holds, so a timer releases only its own.
    background_holds: u64,
}

/// What the thread link directory was built from, besides the rows' titles: a change to any of
/// it scans again. The rows' own changes mark it stale where they apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DirectoryKey {
    /// The merged list's allocation and length: a replaced shell is another list.
    threads_at: usize,
    threads: usize,
    primary: Vec<String>,
    opened: Option<(String, Option<String>)>,
    task_agent: Option<(String, Option<String>)>,
}

/// How linked event batches caught up with what they changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkedBatchCounts {
    /// Batches applied.
    pub(crate) batches: u64,
    /// Batches that synced the chat and the right panel again.
    pub(crate) chat_syncs: u64,
    /// Batches that asked the window to draw again.
    pub(crate) redraws: u64,
}

/// How the merged shell caught up with changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MergeCounts {
    /// Every environment merged again.
    pub(super) full: u64,
    /// Only the changed threads updated in place.
    pub(super) in_place: u64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Lists a saved snapshot in `shells` when `settings` leaves its environment on. Returns the
/// environment it listed.
fn restore_saved_shell(
    bytes: &[u8],
    settings: &LinkedEnvironmentSettings,
    shells: &mut LinkedShells,
) -> Option<String> {
    let snapshot = LinkedShellSnapshot::from_json(bytes)
        .filter(|snapshot| settings.is_enabled(&snapshot.environment_id))?;
    let environment_id = snapshot.environment_id.clone();
    shells.restore_snapshot(snapshot);
    Some(environment_id)
}

/// `ICON_BY_KIND` of `EnvironmentMachineIcon.tsx`, as superheroicons. Linux has no glyph of its
/// own in the set, so it reads as a server.
fn machine_icon_path(kind: Option<&str>) -> &'static str {
    match kind {
        Some("cloud") => "superhero/cloud.svg",
        Some("desktop") => "superhero/desktop.svg",
        Some("laptop") => "superhero/laptop.svg",
        Some("mac-mini") => "superhero/computer-mini.svg",
        Some("mac-studio") => "superhero/computer-studio.svg",
        _ => "superhero/server.svg",
    }
}

/// `resolveEnvironmentMachineKind`: the icon the user chose, else the platform's machine.
fn machine_kind(config: &conn_contract::ServerConfig) -> Option<String> {
    let chosen = config
        .settings
        .environment_icon
        .as_ref()
        .and_then(Option::as_ref)
        .and_then(serde_json::Value::as_str);
    let platform = config
        .environment
        .platform
        .machine
        .as_ref()
        .and_then(serde_json::Value::as_str);
    chosen.or(platform).map(str::to_owned)
}

impl LinkedEnvironments {
    /// Loads the user's choices and lists every saved environment from its last snapshot, as Conn
    /// does from its connection cache. Nothing is read in tests or demo runs.
    pub(super) fn load() -> Self {
        let mut linked = Self::default();
        if !crate::orbit_sync::orbit_sync_enabled_by_env() {
            return linked;
        }
        let started = Instant::now();
        linked.store = LinkedStore::default_store();
        if let Some(store) = &linked.store {
            linked.settings = store.load_settings();
        }
        linked.list_saved_shells();
        linked.load_stats.took = started.elapsed();
        linked
    }

    /// Lists every saved snapshot of a switched-on environment and remembers which file each
    /// came from ([`Self::saved_files`]).
    fn list_saved_shells(&mut self) {
        let Some(store) = &self.store else {
            return;
        };
        let mut files = HashMap::new();
        for (path, stamp, bytes) in store.load_shells_stamped() {
            self.load_stats.bytes += bytes.len();
            let snapshot = LinkedShellSnapshot::from_json(&bytes);
            let environment = snapshot.as_ref().map(|s| s.environment_id.clone());
            if let Some(snapshot) =
                snapshot.filter(|snapshot| self.settings.is_enabled(&snapshot.environment_id))
            {
                self.shells.restore_snapshot(snapshot);
                self.load_stats.count += 1;
            }
            files.insert(path, SavedFile { stamp, environment });
        }
        self.saved_files = Some(files);
    }

    /// Brings the shells the launch listed from `files` in line with the files now: an unchanged
    /// file's shell stays as read, a changed or new file is read, and a removed file's shell goes.
    /// The environments then merge in file-name order, as after reading every file.
    fn revalidate_saved_shells(&mut self, files: &HashMap<PathBuf, SavedFile>) -> LinkedReload {
        let mut reload = LinkedReload::default();
        let Some(store) = &self.store else {
            return reload;
        };
        let current = store.shell_stamps();
        let present: HashSet<&PathBuf> = current.iter().map(|(path, _)| path).collect();
        for (path, file) in files {
            if !present.contains(path)
                && let Some(environment_id) = &file.environment
                && self.shells.remove(environment_id)
            {
                reload.dropped += 1;
            }
        }
        // Each file's environment, in file-name order: the order reading them all lists them in.
        let mut order = Vec::with_capacity(current.len());
        for (path, stamp) in &current {
            let saved = files.get(path);
            if let Some(file) = saved.filter(|file| file.stamp == *stamp) {
                reload.kept += 1;
                order.extend(file.environment.clone());
                continue;
            }
            // Changed: what the launch listed from it goes before the new version lists.
            if let Some(environment_id) = saved.and_then(|file| file.environment.as_ref()) {
                self.shells.remove(environment_id);
            }
            let Some((_, bytes)) = store.read_shell_file(path) else {
                continue;
            };
            reload.read += 1;
            let Some(snapshot) = LinkedShellSnapshot::from_json(&bytes) else {
                continue;
            };
            order.push(snapshot.environment_id.clone());
            if self.settings.is_enabled(&snapshot.environment_id) {
                // The new version replaces whatever its environment lists now.
                self.shells.remove(&snapshot.environment_id);
                self.shells.restore_snapshot(snapshot);
            }
        }
        self.shells.reorder(&order);
        reload
    }

    pub(super) fn shell_for_cache(&self, env: &str) -> Option<&conn_state::ShellState> {
        self.shells.shell(env)
    }

    /// Removes the linked overlay from `shell` so a primary shell update applies to the pure
    /// primary state before the next re-merge.
    pub(super) fn strip_from_shell(&mut self, shell: &mut conn_state::ShellState) {
        self.origins.strip_from(shell);
        self.origins = Origins::default();
    }

    /// The merged shell was replaced whole: none of its rows came from a merge any more, so the
    /// next merge strips nothing from it.
    pub(super) fn forget_merged(&mut self) {
        self.origins = Origins::default();
    }

    pub(super) fn is_linked_thread(&self, thread_id: &str) -> bool {
        self.origins.is_linked_thread(thread_id)
    }

    /// Lists `environment_id` again from its saved snapshot (it was switched back on).
    fn restore_cached(&mut self, environment_id: &str) {
        let Some(store) = &self.store else {
            return;
        };
        for bytes in store.load_shells() {
            if let Some(snapshot) = LinkedShellSnapshot::from_json(&bytes)
                && snapshot.environment_id == environment_id
            {
                self.shells.restore_snapshot(snapshot);
            }
        }
    }

    fn save_settings(&self) {
        if let Some(store) = &self.store
            && let Err(err) = store.save_settings(&self.settings)
        {
            eprintln!("linked environments: could not save choices: {err}");
        }
    }

    pub(super) fn origins(&self) -> &Origins {
        &self.origins
    }

    pub(super) fn is_empty(&self) -> bool {
        self.shells.is_empty() && self.origins == Origins::default()
    }

    /// The machine icon of `environment_id` (`EnvironmentMachineIcon`): its configured icon, else
    /// the platform's machine, else a server.
    pub(super) fn machine_icon(&self, environment_id: &str) -> &'static str {
        machine_icon_path(self.machines.get(environment_id).map(String::as_str))
    }

    /// Machine icons of the linked environments, by environment id, for the sidebar rows.
    pub(super) fn machine_icons(&self) -> HashMap<String, &'static str> {
        self.shells
            .environments()
            .into_iter()
            .map(|environment| {
                let icon = self.machine_icon(&environment.id);
                (environment.id, icon)
            })
            .collect()
    }
}

/// The fleet's primary agent Node, as [`ConnMacApp::agent_node`] finds it.
pub(super) enum AgentNode {
    /// No Node is the fleet's primary agent (or Orbit is off).
    Unknown,
    /// The agent Node is the primary connection.
    Primary,
    /// The agent Node is a linked environment connected here: its id and connection.
    Linked(String, Connection),
    /// The agent Node is known but not connected here: its label.
    Unavailable(String),
}

impl ConnMacApp {
    /// The id of the environment the primary connection talks to: the Orbit server it was paired
    /// as, else the fleet entry at its address, else its address.
    pub(super) fn primary_environment_id(&self) -> String {
        self.orbit
            .active_server_id
            .clone()
            .or_else(|| {
                self.server_url
                    .as_deref()
                    .and_then(|url| self.orbit.fleet.find_by_url(url))
                    .map(|target| target.server_id.clone())
            })
            .or_else(|| self.server_url.clone())
            .unwrap_or_else(|| "primary".to_owned())
    }

    pub(super) fn primary_environment_label(&self) -> String {
        self.server_label
            .clone()
            .or_else(|| {
                self.orbit
                    .fleet
                    .find_by_server_id(&self.primary_environment_id())
                    .map(|target| target.label.clone())
            })
            .unwrap_or_else(|| self.primary_environment_id())
    }

    /// Whether the app lists linked environments at all: a live primary connection and Orbit on.
    fn linking_enabled(&self) -> bool {
        self.connection.is_some() && crate::orbit_sync::orbit_sync_enabled_by_env()
    }

    /// The id a linked environment's own server reports for itself, once its config has loaded.
    pub(super) fn linked_server_environment_id(&self, environment_id: &str) -> Option<&str> {
        self.linked
            .configs
            .get(environment_id)
            .and_then(|config| config.environment_id())
    }

    /// The server config a linked environment reported, once loaded.
    pub(super) fn linked_server_config(
        &self,
        environment_id: &str,
    ) -> Option<&conn_state::providers::ServerConfigState> {
        self.linked.configs.get(environment_id).map(AsRef::as_ref)
    }

    /// The name a linked environment shows under, else its Orbit target id.
    pub(super) fn linked_environment_label(&self, environment_id: &str) -> String {
        self.linked
            .origins()
            .label(environment_id)
            .map_or_else(|| environment_id.to_owned(), str::to_owned)
    }

    /// The linked environment whose server reported `id` as its own, in its live or saved shell.
    pub(super) fn saved_environment_by_server_id(&self, id: &str) -> Option<String> {
        self.linked
            .shells
            .environment_by_configured_id(id)
            .map(str::to_owned)
    }

    /// The Orbit target id of every linked environment the app holds anything of: a shell, a
    /// server config or a connection. Sorted, without repeats.
    pub(super) fn linked_target_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .linked
            .shells
            .environments()
            .into_iter()
            .map(|environment| environment.id)
            .chain(self.linked.configs.keys().cloned())
            .chain(
                self.linked
                    .set
                    .as_ref()
                    .map(|set| set.environment_ids())
                    .unwrap_or_default(),
            )
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The environment a thread of the merged list lives on; `None` is the primary one.
    pub(crate) fn linked_environment_of_thread(&self, thread_id: &str) -> Option<&str> {
        if let Some(opened) = &self.linked.opened_thread
            && opened.id == thread_id
        {
            return opened.linked_environment.as_deref();
        }
        let origins = self.linked.origins();
        if origins.is_linked_thread(thread_id) {
            return Some(origins.environment_of_thread(thread_id));
        }
        // The Tasks panel's agent page, on a machine other than the primary one, for the
        // id-only lookups of a thread no list holds. A primary thread with the same id keeps
        // resolving to the primary environment here, so it never moves away from the main
        // chat. The agent page itself never asks this: it reads, opens and connects by its own
        // `(environment, thread)` key ([`Self::task_agent_key`]).
        self.task_agent_environment(thread_id)
            .filter(|environment| {
                *environment != self.primary_environment_id()
                    && self.shell.find_thread(thread_id).is_none()
            })
    }

    pub(super) fn opened_before_shell(&self, id: &str) -> bool {
        self.linked
            .opened_thread
            .as_ref()
            .is_some_and(|open| open.id == id)
    }

    /// Keep a link's owner until its row arrives, the owner refuses it, or navigation moves on.
    pub(super) fn leave_unlisted_thread(&mut self, next: Option<&str>) {
        self.linked
            .opened_thread
            .take_if(|open| Some(open.id.as_str()) != next);
    }

    pub(super) fn forget_unlisted_thread(&mut self, env: Option<&str>, id: &str) {
        if self.opened_before_shell(id) && self.thread_env(id) == env {
            self.linked.opened_thread = None;
            self.layout
                .selected_thread_id
                .take_if(|selected| selected == id);
        }
    }

    /// The owner was switched off or confirmed gone. Its rows have left the merged shell.
    fn forget_unlisted_thread_on(&mut self, environment: &str) -> bool {
        let Some(open) = self
            .linked
            .opened_thread
            .take_if(|open| open.linked_environment.as_deref() == Some(environment))
        else {
            return false;
        };
        if self.layout.selected_thread_id.as_ref() == Some(&open.id) {
            self.layout.selected_thread_id = None;
            self.select_initial_thread();
        }
        true
    }

    /// Only the owner can confirm or remove this row. Its paged snapshot can omit a live thread.
    pub(super) fn reconcile_opened_thread(
        &mut self,
        owner: Option<&str>,
        item: &conn_state::ShellStreamItem,
    ) {
        use conn_state::ShellStreamItem;
        let Some(open) = self
            .linked
            .opened_thread
            .as_ref()
            .filter(|open| open.linked_environment.as_deref() == owner)
        else {
            return;
        };
        let deleted = match item {
            ShellStreamItem::ThreadRemoved(r) if r.thread_id == open.id => true,
            ShellStreamItem::ThreadUpdated(u) if u.thread.id == open.id => {
                u.thread.deleted_at.is_some()
            }
            ShellStreamItem::Snapshot(s) => {
                let Some(row) = s
                    .snapshot
                    .threads
                    .iter()
                    .chain(&s.snapshot.archived_threads)
                    .find(|row| row.id == open.id)
                else {
                    return;
                };
                row.deleted_at.is_some()
            }
            _ => return,
        };
        if deleted {
            self.layout
                .selected_thread_id
                .take_if(|selected| selected == &open.id);
        }
        self.linked.opened_thread = None;
    }

    pub(crate) fn open_remote_child(
        &mut self,
        environment: &str,
        child: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let primary = self.primary_environment_id();
        if conn_client::perf::enabled()
            && self
                .linked
                .child_click
                .as_ref()
                .is_none_or(|(clicked, _)| clicked != child)
        {
            let connected = self.linked_connection(environment).is_some();
            let cached = self.thread(child).map(|t| t.entries.len());
            conn_client::perf_log!(
                "app.child_click thread={child} environment={environment} connected={connected} cached_entries={cached:?}"
            );
            self.linked.child_click = Some((child.to_owned(), Instant::now()));
            self.linked.child_first_logged = false;
        }
        // Name the environment by its Orbit target id, whichever id the receipt carries: the
        // Hub's environment id, or the id the child's own server reports for itself.
        let environment = match self.link_environment(environment) {
            super::thread_links::LinkEnvironment::Target(target) => target,
            super::thread_links::LinkEnvironment::Primary => primary.clone(),
            super::thread_links::LinkEnvironment::Unknown => environment.to_owned(),
        };
        let environment = environment.as_str();
        // A passive open never wakes an asleep Instance or reaches for a gone one: it says why
        // and opens nothing, not even a saved copy.
        if let Some(message) = self.passive_link_blocked(environment) {
            self.clear_pending_child(cx);
            self.show_child_error(message, cx);
            return;
        }
        if self.shell.find_thread(child).is_some() {
            let owner = self.linked_environment_of_thread(child).unwrap_or(&primary);
            if owner != environment {
                self.clear_pending_child(cx);
                self.chat.update(cx, |chat, cx| {
                    chat.set_error(
                        Some("This thread ID is also in another environment.".to_owned()),
                        cx,
                    )
                });
                return;
            }
            // Its saved copy opens now; its (awake) environment connects to bring it live,
            // unless the user switched it off.
            if environment != primary
                && self.linked_connection(environment).is_none()
                && self.linked.settings.is_enabled(environment)
            {
                self.link_child_environment(environment, cx);
            }
        } else if environment != primary && self.linked_connection(environment).is_none() {
            self.connect_for_child(environment, child, cx);
            return;
        }
        self.clear_pending_child(cx);
        self.linked.opened_thread = self
            .shell
            .find_thread(child)
            .is_none()
            .then(|| OpenedThread {
                id: child.to_owned(),
                linked_environment: (environment != primary).then(|| environment.to_owned()),
            });
        self.select_thread(child, cx);
    }

    /// Opens a subagent whose environment is not connected: links that environment through
    /// Orbit, as Settings › Connections does (an Instance is switched on, and woken when it
    /// sleeps; a switched-off environment is switched on again), and opens the child once it
    /// connects. No pairing card: Orbit mints the pairing.
    fn connect_for_child(&mut self, environment: &str, child: &str, cx: &mut Context<'_, Self>) {
        let Some(target) = self.orbit.fleet.find_by_server_id(environment).cloned() else {
            self.clear_pending_child(cx);
            self.show_child_error(
                format!("Orbit doesn’t list {environment}, the machine this subagent runs on."),
                cx,
            );
            return;
        };
        let label = target.display_title();
        if !self.linked.settings.is_enabled(environment) {
            self.clear_pending_child(cx);
            self.show_child_error(
                format!(
                    "{label} is switched off in Settings › Connections. Switch it on to open this subagent."
                ),
                cx,
            );
            return;
        }
        self.linked.pending_child_gen += 1;
        let generation = self.linked.pending_child_gen;
        self.linked.pending_child = Some(PendingChild {
            environment: environment.to_owned(),
            thread_id: child.to_owned(),
            label: label.clone(),
            from_thread: self.layout.selected_thread_id.clone(),
            generation,
        });
        self.chat.update(cx, |chat, cx| {
            chat.set_error(None, cx);
            chat.set_notice(Some(format!("Connecting to {label}…")), cx);
        });
        self.link_child_environment(environment, cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PENDING_CHILD_TIMEOUT).await;
            let _ = this.update(cx, |app, cx| {
                if app
                    .linked
                    .pending_child
                    .as_ref()
                    .is_some_and(|pending| pending.generation == generation)
                {
                    app.fail_pending_child(
                        format!("Couldn’t reach {label}. It may be asleep or offline."),
                        cx,
                    );
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Connects a child's environment for the user's click: the click (and then the open thread)
    /// is a reason to hold it ([`Self::linked_demand`]), so the plan pairs it through Orbit now,
    /// even when a recent attempt failed. It never wakes an asleep Instance (a passive open is no
    /// Wake; the planner skips asleep Instances) and never changes the user's own links in
    /// Settings › Connections.
    pub(super) fn link_child_environment(&mut self, environment: &str, cx: &mut Context<'_, Self>) {
        if self.orbit.fleet.find_by_server_id(environment).is_none() {
            return;
        }
        self.linked.pair_attempted_at_ms.remove(environment);
        self.linked.pair_failures.remove(environment);
        self.sync_linked_environments(cx);
    }

    /// Why a passive link open (a thread link, a subagent receipt, an agent row without a task)
    /// must not reach `environment` now, or `None` when it may: the primary, a connected
    /// environment and an awake Orbit target pass. An Instance Orbit lists asleep, and an
    /// environment a complete Orbit inventory no longer lists, are refused with words that say
    /// so: such an open never wakes the Instance and never contacts the gone Conn Server.
    pub(super) fn passive_link_blocked(&self, environment: &str) -> Option<String> {
        if environment == self.primary_environment_id()
            || self.linked_connection(environment).is_some()
        {
            return None;
        }
        match self.orbit.fleet.find_by_server_id(environment) {
            Some(target) if !target.is_awake() => Some(format!(
                "{} is asleep. Wake it in Mission Control to open this thread.",
                target.display_title()
            )),
            Some(_) => None,
            // Gone: this device knew it as an Instance, and Orbit's complete Instance inventory
            // no longer has it.
            None => (self
                .orbit
                .fleet
                .instance_environment_ids
                .as_ref()
                .is_some_and(|ids| !ids.contains(environment))
                && (self
                    .orbit
                    .sessions
                    .instance_server_ids
                    .contains(environment)
                    || self
                        .linked
                        .settings
                        .instances
                        .iter()
                        .any(|id| id == environment)))
            .then(|| format!("{environment} is no longer in Orbit, so this thread can’t open.")),
        }
    }

    /// Drops a waiting subagent open once the user leaves the thread it was clicked from, so
    /// its notice, or a late error, never shows in another thread.
    pub(super) fn leave_pending_child(&mut self, selected: &str, cx: &mut Context<'_, Self>) {
        if self
            .linked
            .pending_child
            .as_ref()
            .is_some_and(|pending| pending.from_thread.as_deref() != Some(selected))
        {
            self.clear_pending_child(cx);
        }
    }

    /// Opens the subagent that waited for `environment`, now that it is connected, while the
    /// thread the user clicked it from is still the open one.
    fn open_pending_child(&mut self, environment: &str, cx: &mut Context<'_, Self>) {
        let Some(pending) = self
            .linked
            .pending_child
            .clone()
            .filter(|pending| pending.environment == environment)
        else {
            return;
        };
        if self.layout.selected_thread_id != pending.from_thread {
            self.clear_pending_child(cx);
            return;
        }
        self.open_remote_child(&pending.environment, &pending.thread_id, cx);
    }

    /// Ends a waiting subagent open of `environment` with `message`, when one waits for it.
    fn fail_pending_child_of(
        &mut self,
        environment: &str,
        message: String,
        cx: &mut Context<'_, Self>,
    ) {
        if self
            .linked
            .pending_child
            .as_ref()
            .is_some_and(|pending| pending.environment == environment)
        {
            self.fail_pending_child(message, cx);
        }
    }

    /// Ends the waiting subagent open with `message`, shown only while the thread it was clicked
    /// from is still the open one (a draft opened meanwhile does not go through `select_thread`).
    fn fail_pending_child(&mut self, message: String, cx: &mut Context<'_, Self>) {
        let still_there = self
            .linked
            .pending_child
            .as_ref()
            .is_some_and(|pending| pending.from_thread == self.layout.selected_thread_id);
        self.clear_pending_child(cx);
        if still_there {
            self.show_child_error(message, cx);
        }
    }

    fn clear_pending_child(&mut self, cx: &mut Context<'_, Self>) {
        if self.linked.pending_child.take().is_some() {
            self.chat.update(cx, |chat, cx| chat.set_notice(None, cx));
        }
    }

    fn show_child_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        self.chat
            .update(cx, |chat, cx| chat.set_error(Some(message), cx));
    }

    /// Logs the first message and the live stream of the subagent the user opened from its
    /// parent, timed from the click (`CONN_GPUI_PERF_LOG`). `source` says where the rows came
    /// from: `device` (the cache) or `server`.
    pub(super) fn note_child_open(&mut self, thread_id: &str, live: bool, source: &str) {
        let Some((clicked, at)) = self.linked.child_click.as_ref() else {
            return;
        };
        if clicked != thread_id {
            return;
        }
        let entries = self.thread(thread_id).map_or(0, |t| t.entries.len());
        let ms = at.elapsed().as_secs_f64() * 1000.0;
        if live {
            conn_client::perf_log!(
                "app.child_live thread={thread_id} entries={entries} +{ms:.1}ms"
            );
            self.linked.child_click = None;
        } else if entries > 0 && !self.linked.child_first_logged {
            conn_client::perf_log!(
                "app.child_first_message thread={thread_id} source={source} entries={entries} +{ms:.1}ms"
            );
            self.linked.child_first_logged = true;
        }
    }

    /// Test helper: the Instance a wake is in flight for.
    #[cfg(test)]
    pub(crate) fn waking_instance_for_test(&self) -> Option<i64> {
        self.orbit.waking_instance_id
    }

    /// Test helper: reports `status` for a linked environment, as its connection would.
    #[cfg(test)]
    pub(crate) fn set_linked_status_for_test(
        &mut self,
        environment_id: &str,
        status: ConnectionStatus,
        cx: &mut Context<'_, Self>,
    ) {
        self.linked_status_changed(environment_id.to_owned(), status, cx);
    }

    /// Test helper: the subagent waiting for its environment, as `(environment, thread)`.
    #[cfg(test)]
    pub(crate) fn pending_child_for_test(&self) -> Option<(String, String)> {
        self.linked
            .pending_child
            .as_ref()
            .map(|pending| (pending.environment.clone(), pending.thread_id.clone()))
    }

    /// Test helper: records the id a linked environment's server reports for itself, as its
    /// saved copy keeps it after a restart.
    #[cfg(test)]
    pub(crate) fn set_saved_server_id_for_test(&mut self, environment_id: &str, server_id: &str) {
        self.linked
            .shells
            .set_configured_environment_id(environment_id, server_id);
    }

    /// Test helper: every reason to hold an Instance connected now ([`Self::linked_demand`]).
    #[cfg(test)]
    pub(crate) fn linked_demand_for_test(&self) -> HashSet<String> {
        self.linked_demand()
    }

    /// Test helper: the machines background work needs now.
    #[cfg(test)]
    pub(crate) fn work_demand_for_test(&self) -> HashSet<String> {
        self.linked.work_demand.clone()
    }

    /// Test helper: sets the work demand from `found`, as a refresh does after reading the
    /// stored subagents.
    #[cfg(test)]
    pub(crate) fn apply_work_demand_for_test(
        &mut self,
        found: &[conn_cache::RemoteChildWork],
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_work_demand(found, cx);
    }

    /// Test helper: the Instances switched on in Settings › Connections.
    #[cfg(test)]
    pub(crate) fn linked_instance_settings_for_test(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.linked.settings.instances.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// The environment a project of the merged list lives on; `None` is the primary one.
    pub(crate) fn linked_environment_of_project(&self, project_id: &str) -> Option<&str> {
        let origins = self.linked.origins();
        if origins.is_linked_project(project_id) {
            return Some(origins.environment_of_project(project_id));
        }
        self.linked
            .opened_scratch
            .iter()
            .find(|(_, project)| *project == project_id && self.shell.project(project_id).is_none())
            .map(|(environment, _)| environment.as_str())
    }

    /// Where the fleet's primary agent (orchestrator) Node is, as this app reaches it now.
    pub(super) fn agent_node(&self) -> AgentNode {
        let Some(agent) = self.orbit.fleet.select_primary_agent_node(None) else {
            return AgentNode::Unknown;
        };
        if agent.server_id == self.primary_environment_id() {
            return AgentNode::Primary;
        }
        let connected = matches!(
            self.linked.statuses.get(&agent.server_id),
            Some(ConnectionStatus::Connected)
        );
        match self
            .linked_connection(&agent.server_id)
            .filter(|_| connected)
        {
            Some(connection) => AgentNode::Linked(agent.server_id.clone(), connection),
            None => AgentNode::Unavailable(agent.label.clone()),
        }
    }

    /// Keeps a thread just launched on linked `environment` there until its shell lists it, so a
    /// follow-up sent in between goes to the same server.
    pub(super) fn record_launched_thread(&mut self, thread_id: &str, environment: Option<&str>) {
        if self.shell.find_thread(thread_id).is_some() {
            return;
        }
        if let Some(environment) = environment {
            self.linked.opened_thread = Some(OpenedThread {
                id: thread_id.to_owned(),
                linked_environment: Some(environment.to_owned()),
            });
        }
    }

    /// Remembers the General scratch project `environment` made, until its shell lists it, and
    /// with its saved shell for the next start.
    pub(super) fn record_linked_scratch(&mut self, project_id: String, environment: String) {
        if self
            .linked
            .shells
            .set_scratch_project(&environment, &project_id)
        {
            self.linked.dirty.insert(environment.clone());
        }
        self.linked.opened_scratch.insert(environment, project_id);
    }

    /// The General project's folder of linked `environment`: as its server config says, or said
    /// when its shell was saved.
    pub(super) fn linked_scratch_root(&self, environment: &str) -> Option<&str> {
        self.linked
            .scratch_roots
            .get(environment)
            .map(String::as_str)
            .or_else(|| self.linked.shells.scratch_root(environment))
    }

    /// Whether linked `environment`'s server has named its General project or that one's folder, now
    /// or when its shell was saved.
    pub(super) fn linked_scratch_known(&self, environment: &str) -> bool {
        self.linked_scratch_root(environment).is_some()
            || self.linked.shells.scratch_project(environment).is_some()
    }

    /// Classifies whether `project_id` is a General (scratch) project in linked `environment`,
    /// using that environment's own shell: the General project it is known to have (also from its
    /// saved copy, before its config arrives), or the canonical project root.
    pub(super) fn is_linked_scratch_project(
        &self,
        environment: &str,
        project_id: &str,
        fallback_root: Option<&str>,
    ) -> bool {
        if self
            .linked
            .opened_scratch
            .get(environment)
            .is_some_and(|opened| opened == project_id)
            || self.linked.shells.scratch_project(environment) == Some(project_id)
        {
            return true;
        }
        let canonical_root = self
            .linked
            .shells
            .shell(environment)
            .and_then(|shell| shell.project(project_id))
            .map(|project| project.workspace_root.as_str())
            .or(fallback_root);
        match (self.linked_scratch_root(environment), canonical_root) {
            (Some(scratch), Some(root)) => {
                scratch.trim_end_matches('/') == root.trim_end_matches('/')
            }
            _ => false,
        }
    }

    /// The label of the environment a thread lives on, for its hover card and details
    /// (`environmentLabelById.get(thread.environmentId)`): a linked environment's own label, else
    /// the primary connection's.
    pub(crate) fn hover_environment_label(&self, thread_id: Option<&str>) -> Option<String> {
        thread_id
            .and_then(|id| {
                self.linked_environment_of_thread(id)
                    .and_then(|environment| self.linked.origins().label(environment))
                    .map(str::to_owned)
            })
            .or_else(|| self.server_label.clone())
    }

    pub(super) fn thread_connected(&self, id: &str) -> bool {
        let status = match self.linked_environment_of_thread(id) {
            Some(env) => self.linked.statuses.get(env),
            None => self.status.as_ref(),
        };
        matches!(status, Some(ConnectionStatus::Connected))
    }

    /// The connection of the environment `thread_id` lives on.
    pub(crate) fn connection_for_thread(&self, thread_id: &str) -> Option<Connection> {
        match self.linked_environment_of_thread(thread_id) {
            Some(environment) => self.linked_connection(environment),
            None => self.connection.clone(),
        }
    }

    /// The connection of the environment keyed `env` in the thread stores: the primary
    /// server's URL, or a linked environment's Orbit id.
    pub(crate) fn connection_for_env(&self, env: &str) -> Option<Connection> {
        if self.server_url.as_deref() == Some(env) {
            return self.connection.clone();
        }
        self.linked_connection(env)
    }

    /// The connection of the environment `project_id` lives on.
    pub(crate) fn connection_for_project(&self, project_id: &str) -> Option<Connection> {
        match self.linked_environment_of_project(project_id) {
            Some(environment) => self.linked_connection(environment),
            None => self.connection.clone(),
        }
    }

    /// Every linked environment's id and connection, and whether it is connected now, by id.
    pub(super) fn linked_links(&self) -> Vec<(String, Connection, bool)> {
        let Some(set) = self.linked.set.as_ref() else {
            return Vec::new();
        };
        let mut ids = set.environment_ids();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| {
                let connection = set.connection(&id).cloned()?;
                let connected = matches!(
                    self.linked.statuses.get(&id),
                    Some(ConnectionStatus::Connected)
                );
                Some((id, connection, connected))
            })
            .collect()
    }

    /// The connections of every linked environment that is connected now.
    pub(super) fn linked_connections(&self) -> Vec<Connection> {
        let Some(set) = self.linked.set.as_ref() else {
            return Vec::new();
        };
        let mut ids = set.environment_ids();
        ids.sort();
        ids.iter()
            .filter_map(|id| set.connection(id).cloned())
            .collect()
    }

    pub(super) fn linked_connection(&self, environment_id: &str) -> Option<Connection> {
        self.linked
            .set
            .as_ref()
            .and_then(|set| set.connection(environment_id))
            .cloned()
    }

    /// The connection of the environment a command is for: its thread's, else its project's,
    /// else the primary one.
    pub(crate) fn connection_for_command(
        &self,
        command: &conn_contract::OrchestrationV2Command,
    ) -> Option<Connection> {
        let value = serde_json::to_value(command).ok();
        let field = |name: &str| {
            value
                .as_ref()
                .and_then(|v| v.get(name))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        if let Some(thread_id) = field("threadId") {
            return self.connection_for_thread(&thread_id);
        }
        if let Some(project_id) = field("projectId") {
            return self.connection_for_project(&project_id);
        }
        self.connection.clone()
    }

    /// The provider and model catalog of linked environment `environment` (`None`: the primary
    /// one), or `None` while a linked environment has sent no config.
    pub(crate) fn environment_catalog(
        &self,
        environment: Option<&str>,
    ) -> Option<&conn_state::providers::ModelCatalog> {
        match environment {
            Some(environment) if environment != self.primary_environment_id() => self
                .linked
                .configs
                .get(environment)
                .map(|config| config.catalog()),
            _ => Some(self.server_config.catalog()),
        }
    }

    /// The provider and model catalog of the environment the open thread (or draft) lives on.
    pub(crate) fn active_server_config(
        &self,
    ) -> std::sync::Arc<conn_state::providers::ServerConfigState> {
        match self.context_environment() {
            Some(environment) => self
                .linked
                .configs
                .get(&environment)
                .cloned()
                .unwrap_or_default(),
            None => std::sync::Arc::clone(&self.server_config),
        }
    }

    /// The scratch workspace root of the environment `project_id` lives on.
    pub(crate) fn scratch_root_for_project(&self, project_id: &str) -> Option<String> {
        match self.linked_environment_of_project(project_id) {
            Some(environment) => self.linked_scratch_root(environment).map(str::to_owned),
            None => self.scratch_workspace_root.clone(),
        }
    }

    /// The folder of the thread or draft in view when it is on `environment`'s No project and
    /// the shell does not list that project yet: the server just made it
    /// (`projects.ensureScratch`). The agent runs in the scratch folder then, so Files, the
    /// terminal and the chat use it.
    pub(super) fn scratch_root_of_shown(&self, environment: Option<&str>) -> Option<String> {
        let in_general = match (&self.layout.selected_thread_id, &self.draft) {
            (Some(thread), _) => {
                let project_id = &self.shell.find_thread(thread)?.project_id;
                self.is_scratch_project_in_environment(environment, project_id, None)
            }
            (None, Some(draft)) => {
                draft.machine.is_some()
                    || self.is_scratch_project_in_environment(environment, &draft.project_id, None)
            }
            (None, None) => return None,
        };
        if !in_general {
            return None;
        }
        match environment {
            Some(environment) => self.linked_scratch_root(environment).map(str::to_owned),
            None => self.scratch_workspace_root.clone(),
        }
    }

    /// Records what the primary environment says it is, from its config snapshot.
    pub(super) fn record_primary_machine(
        &mut self,
        event: &conn_contract::ServerConfigStreamEvent,
    ) {
        if let conn_contract::ServerConfigStreamEvent::Snapshot(snapshot) = event {
            self.linked.primary_machine = machine_kind(&snapshot.config);
        }
    }

    /// The machine icon of the primary environment's rows.
    pub(crate) fn primary_machine_icon(&self) -> &'static str {
        machine_icon_path(self.linked.primary_machine.as_deref())
    }

    /// The connection for what the user has open: the selected thread's environment, else the
    /// open draft's (or selected) project's, else the primary one.
    pub(crate) fn context_connection(&self) -> Option<Connection> {
        if let Some(thread_id) = self.layout.selected_thread_id.as_deref() {
            return self.connection_for_thread(thread_id);
        }
        if let Some(draft) = &self.draft {
            return self.connection_for_draft(draft);
        }
        match self.layout.selected_project_id.as_deref() {
            Some(project_id) => self.connection_for_project(project_id),
            None => self.connection.clone(),
        }
    }

    /// Where the terminal of what is open runs: on the thread's server through `terminal.attach`,
    /// in the thread's folder there, also when that server is on this Mac. Before Orbit confirms
    /// a server (`AwaitOrbit`) the terminal waits for that connection and starts nothing here.
    /// Only the offline demo fixture, which has no server, keeps a local shell.
    ///
    /// `folder` is the thread's binding as its record says. A bound folder travels as `cwd` with
    /// [`TerminalFolder::Bound`]: the local shell checks it on this Mac before each launch, and a
    /// remote shell sends it to its server unchanged, never checked here.
    pub(crate) fn terminal_target(
        &self,
        thread_id: Option<&str>,
        folder: conn_state::thread_details::ThreadFolder<'_>,
        unbound_cwd: Option<String>,
    ) -> TerminalTarget {
        use conn_state::thread_details::ThreadFolder;
        let (cwd, folder) = match folder {
            ThreadFolder::Unbound => (unbound_cwd, TerminalFolder::Unbound),
            ThreadFolder::Bound(path) => (Some(path.to_owned()), TerminalFolder::Bound),
            ThreadFolder::InvalidBinding => (None, TerminalFolder::Invalid),
        };
        let environment = self.context_environment();
        let remote = runs_on_server(
            environment.is_some(),
            self.server_url.as_deref(),
            self.offline_demo,
        );
        let label = match environment.as_deref() {
            Some(id) => self
                .linked
                .origins()
                .label(id)
                .map_or_else(|| id.to_owned(), str::to_owned)
                .into(),
            None => self.server_label.clone(),
        };
        TerminalTarget {
            key: SessionKey {
                environment,
                thread: thread_id.map(str::to_owned),
            },
            cwd,
            folder,
            label,
            remote,
            start: if remote {
                self.terminal_start()
            } else {
                // The offline demo has no server, so nothing to join and no other Mac.
                TerminalStart::Start
            },
        }
    }

    /// The environment [`Self::context_connection`] belongs to; `None` is the primary one.
    pub(super) fn context_environment(&self) -> Option<String> {
        if let Some(thread_id) = self.layout.selected_thread_id.as_deref() {
            return self
                .linked_environment_of_thread(thread_id)
                .map(str::to_owned);
        }
        if let Some(draft) = &self.draft {
            return self.linked_environment_of_draft(draft);
        }
        self.linked_environment_of_project(self.layout.selected_project_id.as_deref()?)
            .map(str::to_owned)
    }

    /// The base URL of the server that owns the current thread or draft.
    pub(super) fn context_server_url(&self, environment: Option<&str>) -> Option<&str> {
        match environment {
            Some(id) => self.linked.urls.get(id).map(String::as_str),
            None => self.server_url.as_deref(),
        }
    }

    /// The fleet as Devices of the shown thread has it, with the machine that thread runs on.
    fn thread_device_fleet(&mut self) -> conn_panel_device::DeviceFleet {
        let current = self
            .context_environment()
            .unwrap_or_else(|| self.primary_environment_id());
        self.device_fleet(Some(&current))
    }

    /// The Hub's nodes and ready VMs, as Devices shows them. Neither needs a connected server.
    /// `current` is the environment whose machine is the current one: `None` where no thread is.
    pub(super) fn device_fleet(&mut self, current: Option<&str>) -> conn_panel_device::DeviceFleet {
        let is_current = |environment: Option<&str>| current.is_some() && environment == current;
        let hub = self.orbit.fleet_client();
        let fleet = &self.orbit.fleet;
        let vms = hub.iter().flat_map(|hub| {
            fleet
                .screen_discovery_instances()
                .map(|vm| conn_panel_device::ScreenCandidate {
                    label: vm.name.clone(),
                    host: vm.node_name.clone(),
                    current: is_current(vm.environment_id.as_deref()),
                    instance_id: vm.instance_id,
                    hub: hub.clone(),
                    runtime: crate::live::RT.handle().clone(),
                })
        });
        conn_panel_device::DeviceFleet {
            // The registry lists at least the Hub's own node, so an empty one was not read yet.
            nodes: (!fleet.registry_nodes.is_empty()).then(|| fleet.registry_nodes.clone()),
            read: self.orbit.fleet_reads,
            vms: vms.collect(),
            local_node: self
                .orbit
                .node
                .as_ref()
                .map(|node| node.name.clone())
                .or_else(|| fleet.local_node_name.clone()),
            current_node: fleet
                .nodes
                .iter()
                .find(|target| is_current(Some(&target.server_id)))
                .and_then(|target| target.node_name())
                .map(str::to_owned),
            hub: hub.clone(),
            refused: self.orbit.refused.is_some(),
        }
    }

    /// The node that hosts the threads of `environment`: that of the fleet target with exactly this id. Never this Mac,
    /// the selected chat or a label instead.
    pub(super) fn thread_host_node(&self, environment: &str) -> Result<String, String> {
        let fleet = &self.orbit.fleet;
        let mut hosts = fleet
            .nodes
            .iter()
            .chain(&fleet.instances)
            .filter(|target| target.server_id == environment)
            .map(|target| target.node_name());
        let Some(host) = hosts.next().flatten() else {
            return Err(
                "Orbit does not say which Mac hosts this thread. Name the Mac to connect to."
                    .to_owned(),
            );
        };
        if hosts.any(|other| other != Some(host)) {
            return Err(
                "Orbit lists this thread's server on more than one machine. Name the Mac to connect to."
                    .to_owned(),
            );
        }
        Ok(host.to_owned())
    }

    /// Whether the chat was last pointed at `environment` (`None`: the primary one).
    pub(super) fn chat_shows_environment(&self, environment: Option<&str>) -> bool {
        self.linked.chat_env.as_deref() == environment
    }

    /// Hands [`Self::device_fleet`] to the right panel, and to the panel windows, which belong to
    /// no thread, without a current machine.
    pub(super) fn sync_device_fleet(&mut self, cx: &mut Context<'_, Self>) {
        let fleet = self.thread_device_fleet();
        self.right_panel
            .update(cx, |panel, cx| panel.set_device_fleet(fleet, cx));
        let fleet = self.device_fleet(None);
        self.update_panel_windows(cx, |view, cx| view.set_fleet(&fleet, cx));
    }

    /// Points the chat and the right panel at the connection of what is open, when that moved to
    /// another environment since the last call, or that environment got another connection. A
    /// draft on a machine without a connection yet has none here either, so nothing of the
    /// server shown before (its models, its uploads) reaches the draft.
    pub(super) fn sync_chat_environment(&mut self, cx: &mut Context<'_, Self>) {
        let environment = self.context_environment();
        let connection = self.context_connection();
        let linked = connection.clone().filter(|_| environment.is_some());
        let machine_draft = self.layout.selected_thread_id.is_none()
            && self
                .draft
                .as_ref()
                .is_some_and(|d| d.machine.is_some() || d.home.is_some());
        let same_connection = match (&self.linked.chat_connection, &linked) {
            (Some(shown), Some(now)) => shown.same_connection(now),
            (None, None) => true,
            // Only a draft is taken off a connection that went away.
            (Some(_), None) => !machine_draft,
            (None, Some(_)) => false,
        };
        if environment == self.linked.chat_env && same_connection {
            return;
        }
        if connection.is_none() && !machine_draft {
            return;
        }
        let url = self
            .context_server_url(environment.as_deref())
            .map(str::to_owned);
        self.linked.chat_env = environment;
        self.linked.chat_connection = linked;
        self.push_server_config(cx);
        self.chat.update(cx, |chat, cx| {
            chat.set_environment_key(url);
            chat.set_connection(connection.clone(), cx);
        });
        self.right_panel
            .update(cx, |panel, cx| panel.set_connection(connection, cx));
        self.sync_device_fleet(cx);
    }

    /// Merges the linked environments' shells into `self.shell` again. Call after the primary
    /// shell or a linked one changed.
    pub(super) fn remerge_linked_shells(&mut self) {
        self.sync_hub_environment_ids();
        if self.linked.is_empty() {
            return;
        }
        self.record_configured_ids();
        let primary_id = self.primary_environment_id();
        let primary_label = self.primary_environment_label();
        self.linked.origins = self.linked.shells.merge_into(
            &primary_id,
            &primary_label,
            &mut self.shell,
            &self.linked.origins,
        );
        self.linked.merges.full += 1;
        self.invalidate_thread_directory();
        self.apply_unlisted_environments();
    }

    /// Keeps the list to the user's machines: a merged Orbit Instance the user did not link in
    /// Settings › Connections (connected only for a subagent, a task's agent or a look) lists no
    /// rows. Nodes and linked Instances list theirs. Returns whether it changed.
    pub(super) fn apply_unlisted_environments(&mut self) -> bool {
        let unlisted: HashSet<String> = self
            .linked_target_ids()
            .into_iter()
            .filter(|id| {
                self.orbit
                    .fleet
                    .find_by_server_id(id)
                    .is_some_and(|target| target.is_instance())
                    && !self.linked.settings.instances.contains(id)
            })
            .collect();
        self.shell.set_unlisted_environments(unlisted)
    }

    /// Hands the merge the id each server's config reports for itself: a delegated task names
    /// its parent's environment by it, while merges name environments by Orbit target id or URL.
    /// Only held shells take one, so a switched-off environment's config claims nothing. A
    /// changed id is saved with the shell. The primary's id comes from the connected primary's
    /// config only: the saved `primary_environment` may still name the server switched away
    /// from. Returns whether any changed.
    fn record_configured_ids(&mut self) -> bool {
        let mut changed = self
            .linked
            .shells
            .set_primary_configured_id(self.server_config.environment_id());
        let reported: Vec<(String, String)> = self
            .linked
            .configs
            .iter()
            .filter_map(|(target, config)| {
                Some((target.clone(), config.environment_id()?.to_owned()))
            })
            .collect();
        for (target, configured) in reported {
            if self
                .linked
                .shells
                .set_configured_environment_id(&target, &configured)
            {
                self.linked.dirty.insert(target);
                changed = true;
            }
        }
        // Its General project too: a shell listed again since its server named it lacks it.
        for (target, root) in &self.linked.scratch_roots {
            if self.linked.shells.set_scratch_root(target, Some(root)) {
                self.linked.dirty.insert(target.clone());
            }
        }
        for (target, project) in &self.linked.opened_scratch {
            if self.linked.shells.set_scratch_project(target, project) {
                self.linked.dirty.insert(target.clone());
            }
        }
        changed
    }

    /// Merges again when a server reported an environment id the merged shell does not know
    /// yet, so tasks delegated from its threads roll up to them.
    pub(super) fn sync_environment_aliases(&mut self) {
        if !self.linked.is_empty() && self.record_configured_ids() {
            self.remerge_linked_shells();
        }
    }

    /// Catches the merged shell up with primary shell items it already applied in place. Only a
    /// snapshot, a project change or a thread a linked environment also holds merges again.
    pub(super) fn merge_after_primary_change(&mut self, change: &ShellChange) {
        if self
            .linked
            .shells
            .primary_change_needs_merge(&self.shell, change)
        {
            self.remerge_linked_shells();
        }
    }

    /// Catches the merged shell up with the linked environments' shell changes of one batch:
    /// in place, thread by thread, unless a change needs every environment merged again.
    fn merge_linked_changes(&mut self, changes: Vec<(String, ShellChange)>) {
        if changes.iter().any(|(_, change)| change.projects_changed) {
            self.remerge_linked_shells();
            return;
        }
        let mut by_environment: Vec<(String, Vec<String>)> = Vec::new();
        for (environment, change) in changes {
            match by_environment.iter_mut().find(|(id, _)| *id == environment) {
                Some((_, ids)) => ids.extend(change.threads_changed),
                None => by_environment.push((environment, change.threads_changed)),
            }
        }
        for (environment, ids) in by_environment {
            if !self.linked.shells.update_merged(
                &environment,
                &ids,
                &mut self.shell,
                &mut self.linked.origins,
            ) {
                self.remerge_linked_shells();
                return;
            }
            self.linked.merges.in_place += 1;
        }
    }

    /// Catches up with one batch's linked shell changes: the merged shell, the kept threads and
    /// the Settled shelf, once for the whole batch.
    fn settle_linked_changes(
        &mut self,
        changes: Vec<(String, ShellChange)>,
        cx: &mut Context<'_, Self>,
    ) {
        if changes.is_empty() {
            return;
        }
        self.merge_linked_changes(changes);
        self.schedule_kept(cx);
        self.schedule_work_demand(cx);
        self.drive_older_pages(cx);
        // A thread started on a linked environment opens once it is listed.
        if let Some(pending_id) = self.pending_open_thread.clone()
            && self.can_open_pending_thread(&pending_id)
        {
            self.pending_open_thread = None;
            self.select_thread(pending_id, cx);
        }
    }

    /// Applies one shell item of `owner`. Returns how its shell changed, and whether a thread
    /// came, went or took another title. A thread update equal to the copy the shell holds
    /// reports no change, so the merged shell, the chat and the window leave it alone.
    fn apply_linked_shell_item(
        &mut self,
        owner: &str,
        item: conn_state::ShellStreamItem,
    ) -> Option<(ShellChange, bool)> {
        self.reconcile_opened_thread(Some(owner), &item);
        let (changes, titles_changed) = self.linked_item_effect(owner, &item);
        let mut change = self.linked.shells.apply(owner, item)?;
        if !changes {
            change.threads_changed.clear();
        }
        Some((change, changes && titles_changed))
    }

    /// Test helper: one batch of `environment_id`'s shell items, applied and caught up with as
    /// its connection's batch loop does ([`Self::finish_linked_batch`]).
    #[cfg(test)]
    pub(crate) fn apply_linked_shell_batch_for_test(
        &mut self,
        environment_id: &str,
        items: Vec<conn_state::ShellStreamItem>,
        cx: &mut Context<'_, Self>,
    ) {
        let mut batch = LinkedBatch {
            full_merges_before: self.linked.merges.full,
            ..LinkedBatch::default()
        };
        for item in items {
            let Some((change, titles_changed)) = self.apply_linked_shell_item(environment_id, item)
            else {
                continue;
            };
            if change.projects_changed || !change.threads_changed.is_empty() {
                batch.titles_changed |= titles_changed;
                batch.changes.push((environment_id.to_owned(), change));
            }
        }
        self.finish_linked_batch(batch, cx);
    }

    /// Test helper: delivers `event` from the linked environment `environment_id`'s connection.
    #[cfg(test)]
    pub(crate) fn apply_linked_event_for_test(
        &mut self,
        environment_id: &str,
        event: ClientEvent,
        cx: &mut Context<'_, Self>,
    ) {
        // Tagged with the connection held now, so it applies as that connection's batch loop
        // applies it; with none held it is dropped, as a dropped connection's event is.
        let generation = self
            .linked
            .set
            .as_ref()
            .and_then(|set| set.generation(environment_id))
            .unwrap_or(0);
        let event = EnvironmentEvent {
            environment_id: environment_id.to_owned(),
            generation,
            event,
        };
        self.apply_linked_batch(vec![event], cx);
    }

    /// How often the merged shell was rebuilt or updated in place.
    #[cfg(test)]
    pub(super) fn merge_counts_for_test(&self) -> MergeCounts {
        self.linked.merges
    }

    /// How long `environment`'s dirty shell must still wait before it may be written; zero when
    /// it may now.
    fn linked_save_wait(&self, environment: &str, now: Instant) -> Duration {
        self.linked
            .saved_at
            .get(environment)
            .map_or(Duration::ZERO, |at| {
                SHELL_SAVE_INTERVAL.saturating_sub(now.saturating_duration_since(*at))
            })
    }

    /// Captures the dirty shells that are due: every one with `flush`, else those not saved within
    /// [`SHELL_SAVE_INTERVAL`]. Only a synced shell is saved, never one that was
    /// merely restored. An unsynced one stays dirty until it syncs.
    fn take_linked_shell_writes(&mut self, flush: bool) -> Vec<ShellWrite> {
        let now = Instant::now();
        let mut ids: Vec<String> = self.linked.dirty.iter().cloned().collect();
        ids.sort();
        let mut writes = Vec::new();
        for id in ids {
            if !flush && !self.linked_save_wait(&id, now).is_zero() {
                continue;
            }
            match self.linked.shells.shell(&id) {
                None => {
                    self.linked.dirty.remove(&id);
                }
                Some(shell) if !shell.synchronized => {
                    if flush {
                        self.linked.dirty.remove(&id);
                    }
                }
                Some(_) => {
                    self.linked.dirty.remove(&id);
                    if let Some(snapshot) = self.linked.shells.snapshot(&id) {
                        self.linked.saved_at.insert(id, now);
                        writes.push(ShellWrite {
                            serial: SHELL_SERIAL.fetch_add(1, Ordering::Relaxed) + 1,
                            snapshot,
                        });
                    }
                }
            }
        }
        writes
    }

    /// Saves the shells that changed, off the main thread (Conn:
    /// `EnvironmentShellState.persistLatest`). A shell is written at most every
    /// [`SHELL_SAVE_INTERVAL`]: the file is megabytes, and a running thread changes
    /// the shell every few seconds. A change inside the interval waits for a timer, and the quit
    /// writes what is left ([`Self::linked_on_quit`]).
    fn schedule_linked_shell_save(&mut self, cx: &mut Context<'_, Self>) {
        let Some(store) = self
            .linked
            .store
            .clone()
            .filter(|_| crate::handover::saves_allowed())
        else {
            return;
        };
        if self.linked.dirty.is_empty() {
            return;
        }
        let writes = self.take_linked_shell_writes(false);
        if !writes.is_empty() {
            crate::live::RT.spawn_blocking(move || write_linked_shells(&store, writes));
        }
        if self.linked.save_armed {
            return;
        }
        let now = Instant::now();
        let Some(wait) = self
            .linked
            .dirty
            .iter()
            .map(|id| self.linked_save_wait(id, now))
            .filter(|wait| !wait.is_zero())
            .min()
        else {
            return;
        };
        self.linked.save_armed = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                app.linked.save_armed = false;
                app.schedule_linked_shell_save(cx);
            });
        })
        .detach();
    }

    /// The writes a quit runs: the primary thread list (queued on its engine), the linked
    /// shells, then the panel layout (the write in flight finishes, and the latest layout
    /// follows if it differs).
    ///
    /// GPUI gives every quit hook 200 ms in total. The two run side by side, so a slow panel
    /// write cannot keep the shells from being written: their writes have no await point.
    ///
    /// After an update handover the new copy owns these files, and a guest that quits before
    /// taking over has nothing of its own to keep: neither writes the shells.
    pub(super) fn quit_saves(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> impl std::future::Future<Output = ()> + use<> {
        let primary = self.save_primary_shell(true);
        let linked = self.linked_on_quit();
        let panels = self.thread_panels_on_quit(cx);
        // Quitting keeps the panel windows: they come back with the next launch.
        self.flush_panel_windows_now(cx);
        let session = self.session_state_on_quit(cx);
        async move {
            let primary = async move {
                if let Some(written) = primary {
                    written.await;
                }
            };
            futures::future::join4(primary, linked, panels, session).await;
        }
    }

    /// Writes the dirty linked shells at quit, at once and in this call. Waits for a write in
    /// flight, so this one lands last.
    pub(super) fn linked_on_quit(&mut self) -> impl std::future::Future<Output = ()> + use<> {
        let store = self
            .linked
            .store
            .clone()
            .filter(|_| crate::handover::saves_allowed());
        let writes = if store.is_some() {
            self.take_linked_shell_writes(true)
        } else {
            Vec::new()
        };
        async move {
            if let Some(store) = store
                && !writes.is_empty()
            {
                write_linked_shells(&store, writes);
            }
        }
    }

    /// The linked environments for Settings: every one this device lists, saved or switched off,
    /// with how it stands.
    pub(crate) fn linked_settings_rows(&self) -> Vec<crate::orbit_sync::LinkedEnvironmentInfo> {
        use crate::orbit_sync::{LinkedEnvironmentInfo, LinkedEnvironmentState};
        let primary = self.primary_environment_id();
        let mut ids: Vec<String> = self
            .linked
            .shells
            .environments()
            .into_iter()
            .map(|environment| environment.id)
            .collect();
        // A switched-off environment stays listed to be switched back on; so does a paired one
        // the Hub still lists that has no threads yet.
        for id in self
            .linked
            .settings
            .disabled
            .iter()
            .chain(self.orbit.sessions.sessions.keys())
        {
            let known = self.linked.settings.disabled.contains(id)
                || self.orbit.fleet.find_by_server_id(id).is_some();
            if *id != primary && known && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let mut rows: Vec<LinkedEnvironmentInfo> = ids
            .into_iter()
            .map(|id| {
                let label = self
                    .linked
                    .shells
                    .label(&id)
                    .map(str::to_owned)
                    .or_else(|| {
                        self.orbit
                            .fleet
                            .find_by_server_id(&id)
                            .map(|target| target.label.clone())
                    })
                    .unwrap_or_else(|| id.clone());
                let enabled = self.linked.settings.is_enabled(&id);
                let state = if !enabled {
                    LinkedEnvironmentState::Off
                } else {
                    match self.linked.statuses.get(&id) {
                        Some(ConnectionStatus::Connected) => LinkedEnvironmentState::Connected,
                        Some(
                            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. },
                        ) => LinkedEnvironmentState::Connecting,
                        _ => LinkedEnvironmentState::Offline,
                    }
                };
                let thread_count = self
                    .linked
                    .shells
                    .shell(&id)
                    .map_or(0, |shell| shell.threads.len());
                LinkedEnvironmentInfo {
                    id,
                    label,
                    enabled,
                    state,
                    thread_count,
                }
            })
            .collect();
        rows.sort_by_key(|a| a.label.to_lowercase());
        rows
    }

    /// The Instance servers the user chose to link (switched on in Settings). A session this
    /// device holds is a credential, not a link: work connects such a server only while it needs
    /// it ([`Self::linked_demand`]).
    pub(crate) fn linked_instance_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.linked.settings.instances.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// Every reason this app has now to hold an Instance connected beside the user's own links,
    /// by Orbit target: background work ([`LinkedEnvironments::work_demand`]), a subagent the
    /// user clicked while its machine was not connected, and the thread in view (a settled one
    /// too, while it is open). Shared machines count once; a connection goes when its last
    /// reason does.
    pub(super) fn linked_demand(&self) -> HashSet<String> {
        let mut demand = self.linked.work_demand.clone();
        if let Some(pending) = &self.linked.pending_child {
            demand.insert(pending.environment.clone());
        }
        // The Tasks panel's agent page holds its machine while it is open.
        if let Some(thread) = self.task_agent_thread()
            && let Some(environment) = self.task_agent_environment(thread)
        {
            demand.insert(environment.to_owned());
        }
        if let Some(viewed) = self
            .layout
            .selected_thread_id
            .as_deref()
            .and_then(|id| self.linked_environment_of_thread(id))
        {
            demand.insert(viewed.to_owned());
        }
        demand
    }

    /// Works out again which machines background work needs, a moment after something that can
    /// change it: a thread's subagents, the thread list, a relaunch. One refresh runs at a time.
    pub(super) fn schedule_work_demand(&mut self, cx: &mut Context<'_, Self>) {
        if self.linked.demand_refreshing {
            self.linked.demand_dirty = true;
            return;
        }
        self.linked.demand_refreshing = true;
        self.linked.demand_dirty = false;
        let queries = self.remote_children_queries();
        let held = self.held_remote_children();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(WORK_DEMAND_DELAY).await;
            let task = crate::live::RT.spawn(async move {
                let mut found = held;
                for query in queries {
                    match query.await {
                        Ok(rows) => found.extend(rows),
                        Err(err) => eprintln!("work demand: reading stored subagents: {err}"),
                    }
                }
                found
            });
            let found = task.await.unwrap_or_default();
            let _ = this.update(cx, |app, cx| {
                app.linked.demand_refreshing = false;
                app.apply_work_demand(&found, cx);
                if app.linked.demand_dirty {
                    app.schedule_work_demand(cx);
                }
            });
        })
        .detach();
    }

    /// Sets the work demand from the remote subagents still at work (`found`) and the thread
    /// list, and re-plans when it changed.
    fn apply_work_demand(
        &mut self,
        found: &[conn_cache::RemoteChildWork],
        cx: &mut Context<'_, Self>,
    ) {
        let primary = self.primary_environment_id();
        let mut demand = HashSet::new();
        for work in found {
            // Only for a thread still open in the user's list.
            let open = self
                .shell
                .find_thread(&work.parent_thread_id)
                .is_some_and(|parent| {
                    parent.settled_at.is_none()
                        && parent.archived_at.is_none()
                        && parent.deleted_at.is_none()
                });
            if !open {
                continue;
            }
            let environment = match self.link_environment(&work.environment_id) {
                super::thread_links::LinkEnvironment::Target(target) => target,
                super::thread_links::LinkEnvironment::Primary => continue,
                super::thread_links::LinkEnvironment::Unknown => work.environment_id.clone(),
            };
            if environment != primary {
                demand.insert(environment);
            }
        }
        // A machine that holds an unsettled thread of the user's (saved or live).
        for thread in self.shell.top_level_active_threads() {
            if let Some(environment) = self.linked_environment_of_thread(&thread.id) {
                demand.insert(environment.to_owned());
            }
        }
        if demand != self.linked.work_demand {
            if conn_client::perf::enabled() {
                let mut ids: Vec<&String> = demand.iter().collect();
                ids.sort();
                conn_client::perf_log!("app.work_demand environments={ids:?}");
            }
            self.linked.work_demand = demand;
            self.sync_linked_environments(cx);
            cx.notify();
        }
    }

    /// Conn's per-environment switch (`setEnabled`): off holds the environment off and takes its
    /// threads out of the list while it stays saved; on connects it again and lists them.
    pub(crate) fn set_linked_environment_enabled(
        &mut self,
        environment_id: &str,
        enabled: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.linked.settings.set_enabled(environment_id, enabled) {
            return;
        }
        // The user's switch is a retry: neither a failed pairing nor the last attempt holds it
        // back.
        self.linked.pair_failures.remove(environment_id);
        self.linked.pair_attempted_at_ms.remove(environment_id);
        self.linked.save_settings();
        if enabled {
            self.linked.restore_cached(environment_id);
        } else {
            if let Some(set) = self.linked.set.as_mut() {
                set.disconnect(environment_id);
                self.stop_engine(environment_id);
            }
            self.linked.statuses.remove(environment_id);
            self.linked.freshly_paired.remove(environment_id);
            self.forget_connection(Some(environment_id));
            self.linked.shells.remove(environment_id);
        }
        self.remerge_linked_shells();
        if !enabled {
            self.forget_unlisted_thread_on(environment_id);
        }
        self.sync_linked_environments(cx);
        self.sync_chat(cx);
        self.refresh_settings_orbit_info(cx);
        cx.notify();
    }

    /// Links an Orbit Instance's server (or stops choosing it): once it runs it is paired and kept
    /// like a Node's, and its threads list from the saved copy while it sleeps.
    pub(crate) fn set_linked_instance(
        &mut self,
        server_id: &str,
        linked: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let changed = if linked {
            self.linked.settings.instances.insert(server_id.to_owned())
        } else {
            self.linked.settings.instances.remove(server_id)
        };
        if !changed {
            return;
        }
        self.linked.pair_failures.remove(server_id);
        self.linked.pair_attempted_at_ms.remove(server_id);
        self.linked.save_settings();
        self.sync_linked_environments(cx);
        self.refresh_settings_orbit_info(cx);
        cx.notify();
    }

    /// Test helper: lists `shell` as the threads of a linked environment, as its connection would.
    #[cfg(test)]
    pub(crate) fn add_linked_shell_for_test(
        &mut self,
        environment_id: &str,
        label: &str,
        shell: conn_state::ShellState,
        cx: &mut Context<'_, Self>,
    ) {
        self.linked.shells.ensure(environment_id, label);
        self.linked.shells.restore(environment_id, shell);
        self.remerge_linked_shells();
        self.schedule_recovered_panel_retry(cx);
        cx.notify();
    }

    /// Test helper: connects `config` as the linked environment `environment_id`.
    #[cfg(test)]
    pub(crate) fn connect_linked_for_test(
        &mut self,
        environment_id: &str,
        config: ServerConfig,
        cx: &mut Context<'_, Self>,
    ) {
        self.connect_linked(
            environment_id.to_owned(),
            environment_id.to_owned(),
            config,
            false,
            cx,
        );
    }

    /// Test helper: whether the primary connection reports Connected.
    #[cfg(test)]
    pub(crate) fn connected_for_test(&self) -> bool {
        matches!(self.status, Some(ConnectionStatus::Connected))
    }

    /// Test helper: whether a linked environment's connection reports Connected.
    #[cfg(test)]
    pub(crate) fn linked_connected_for_test(&self, environment_id: &str) -> bool {
        matches!(
            self.linked.statuses.get(environment_id),
            Some(ConnectionStatus::Connected)
        )
    }

    /// Test helper: whether the primary connection is connected.
    #[cfg(test)]
    pub(crate) fn primary_connected_for_test(&self) -> bool {
        matches!(self.status, Some(ConnectionStatus::Connected))
    }

    /// Test helper: the Orbit fleet the app knows.
    #[cfg(test)]
    pub(crate) fn set_fleet_for_test(&mut self, fleet: conn_desktop::orbit::OrbitFleet) {
        self.orbit.fleet = fleet;
        self.orbit.fleet_known = true;
        self.orbit.fleet_reads += 1;
    }

    /// Test helper: what is saved of a linked environment's shell between launches.
    #[cfg(test)]
    pub(crate) fn linked_snapshot_for_test(&self, environment_id: &str) -> Option<Vec<u8>> {
        self.linked.shells.snapshot(environment_id)?.to_json().ok()
    }

    /// Test helper: lists a saved linked shell, as a launch does before its server answers.
    #[cfg(test)]
    pub(crate) fn restore_linked_snapshot_for_test(
        &mut self,
        bytes: &[u8],
        cx: &mut Context<'_, Self>,
    ) {
        restore_saved_shell(bytes, &self.linked.settings, &mut self.linked.shells);
        self.remerge_linked_shells();
        cx.notify();
    }

    /// Test helper: the saved Orbit session IDs.
    #[cfg(test)]
    pub(crate) fn orbit_session_ids_for_test(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Test helper: the scratch workspace root a linked environment reported.
    #[cfg(test)]
    pub(crate) fn set_linked_scratch_root_for_test(&mut self, environment_id: &str, root: &str) {
        self.linked
            .scratch_roots
            .insert(environment_id.to_owned(), root.to_owned());
    }

    /// Test helper: the id of the environment this app is connected to.
    #[cfg(test)]
    pub(crate) fn primary_environment_id_for_test(&self) -> String {
        self.primary_environment_id()
    }

    /// Test helper: a linked environment's provider catalog.
    #[cfg(test)]
    pub(crate) fn set_linked_config_for_test(
        &mut self,
        environment_id: &str,
        config: std::sync::Arc<conn_state::providers::ServerConfigState>,
    ) {
        self.linked
            .configs
            .insert(environment_id.to_owned(), config);
    }

    /// Test helper: the subagent request the merged list flags on `thread_id`.
    #[cfg(test)]
    pub(crate) fn merged_subagent_request_for_test(
        &self,
        thread_id: &str,
    ) -> Option<conn_state::PendingSubagentRequest> {
        self.shell.subagent_request(thread_id)
    }

    /// Test helper: the active threads the sidebar lists, in no particular order.
    #[cfg(test)]
    pub(crate) fn listed_thread_ids_for_test(&self) -> Vec<String> {
        self.shell
            .top_level_active_threads()
            .map(|thread| thread.id.clone())
            .collect()
    }

    /// Test helper: the ids of every thread of the merged list.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn merged_thread_ids_for_test(&self) -> Vec<String> {
        self.shell.threads.iter().map(|t| t.id.clone()).collect()
    }

    /// Test helper: older settled threads the shelf has not loaded, over every environment.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn unloaded_older_settled_for_test(&self) -> usize {
        self.shell.unloaded_older_settled(None)
    }

    /// Test helper: the catalog the composer reads now.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn active_server_config_is_primary_for_test(&self) -> bool {
        std::sync::Arc::ptr_eq(&self.active_server_config(), &self.server_config)
    }

    /// Test helper: the environment a thread of the merged list lives on.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn thread_environment_for_test(&self, thread_id: &str) -> Option<String> {
        self.linked_environment_of_thread(thread_id)
            .map(str::to_owned)
    }

    /// `retry` on a Settled page that failed on a linked environment.
    pub(super) fn retry_linked_older_pages(&mut self) {
        self.linked.shells.retry_older_pages();
        self.remerge_linked_shells();
    }

    /// The Settled shelf pages every environment on its own cut: scopes each linked environment
    /// to its projects in the shelf's scope (`useOlderSettledShelfGrowth`). Merges again only
    /// when a scope changed.
    pub(super) fn sync_linked_older_scopes(&mut self) {
        let environments: Vec<String> = self
            .linked
            .shells
            .environments()
            .into_iter()
            .map(|environment| environment.id)
            .collect();
        if environments.is_empty() {
            return;
        }
        let scope = self.older_scope();
        let mut scope_changed = false;
        for environment in &environments {
            let environment_scope: Option<Vec<String>> = scope.as_ref().map(|ids| {
                ids.iter()
                    .filter(|id| {
                        conn_state::orbit_filing_id(id).is_some()
                            || self.linked_environment_of_project(id) == Some(environment.as_str())
                    })
                    .cloned()
                    .collect()
            });
            if self
                .linked
                .shells
                .older_scope_differs(environment, &environment_scope)
            {
                self.linked
                    .shells
                    .set_older_scope(environment, environment_scope);
                scope_changed = true;
            }
        }
        if scope_changed {
            self.remerge_linked_shells();
        }
    }

    /// Whether a linked environment has an older page to read once the open shelf lists fewer
    /// rows than it shows.
    pub(super) fn linked_older_page_possible(&self) -> bool {
        self.linked
            .shells
            .environments()
            .into_iter()
            .any(|environment| {
                self.linked
                    .shells
                    .next_older_page(&environment.id, 0, usize::MAX)
                    .is_some()
            })
    }

    /// Reads the next older page of each linked environment that has one while the open shelf
    /// lists `listed` of the `visible` rows it shows, one page at a time per environment. Merges
    /// again only when a read started, so the shelf's footer shows it.
    pub(super) fn start_linked_older_pages(
        &mut self,
        listed: usize,
        visible: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let environments: Vec<String> = self
            .linked
            .shells
            .environments()
            .into_iter()
            .map(|environment| environment.id)
            .collect();
        let mut started = false;
        for environment in environments {
            let Some(connection) = self.linked_connection(&environment) else {
                continue;
            };
            let Some(request) = self
                .linked
                .shells
                .next_older_page(&environment, listed, visible)
            else {
                continue;
            };
            self.linked
                .shells
                .older_page_started(&environment, &request);
            started = true;
            let payload = request.payload();
            cx.spawn(async move |this, cx| {
                let result = connection
                    .call::<_, conn_contract::OrchestrationV2OlderSettledThreadsPage>(
                        "orchestration.getOlderSettledThreads",
                        &payload,
                    )
                    .await;
                let _ = this.update(cx, |app, cx| {
                    match result {
                        Ok(page) => {
                            app.linked
                                .shells
                                .apply_older_page(&environment, &request, page)
                        }
                        Err(err) => {
                            eprintln!("older settled threads of {environment}: {err}");
                            app.linked.shells.older_page_failed(&environment, &request);
                        }
                    }
                    app.remerge_linked_shells();
                    // A page may not fill the shelf, and the next one is read in turn.
                    app.drive_older_pages(cx);
                    cx.notify();
                });
            })
            .detach();
        }
        if started {
            self.remerge_linked_shells();
        }
    }

    /// Drops every linked environment: the primary connection changed, so the old list is stale.
    /// Lists the saved snapshots again. The first connection (no primary connection started
    /// since the launch listed them) keeps the launch's shells of files that did not change and
    /// reads only the rest; any later one reads every file.
    pub(super) fn reset_linked_environments(&mut self) -> LinkedReload {
        let launch_files = self
            .linked
            .saved_files
            .take()
            .filter(|_| self.connection.is_none());
        self.linked.set = None;
        self.linked.origins = Origins::default();
        self.linked.opened_thread = None;
        self.linked.opened_scratch.clear();
        self.linked.statuses.clear();
        self.connection_watch.forget_linked();
        self.linked.dirty.clear();
        self.linked.saved_at.clear();
        let started = Instant::now();
        let mut reload = if let Some(files) = launch_files {
            // Only a primary server config names the primary; none had connected.
            self.linked.shells.set_primary_configured_id(None);
            self.linked.revalidate_saved_shells(&files)
        } else {
            // Which project is General was the server's word: it can be newer than the files.
            let general = self.linked.shells.scratch_identities();
            self.linked.shells = LinkedShells::default();
            let mut read = 0;
            if let Some(store) = &self.linked.store {
                for bytes in store.load_shells() {
                    read += 1;
                    restore_saved_shell(&bytes, &self.linked.settings, &mut self.linked.shells);
                }
            }
            let newer = self.linked.shells.adopt_scratch_identities(general);
            self.linked.dirty.extend(newer);
            LinkedReload {
                full: true,
                read,
                ..LinkedReload::default()
            }
        };
        reload.took = started.elapsed();
        self.linked.pairing.clear();
        // Another primary connection is another route to Orbit: pairings start over.
        self.linked.pair_failures.clear();
        self.linked.pair_attempted_at_ms.clear();
        self.linked.freshly_paired.clear();
        self.invalidate_thread_directory();
        self.linked.urls.clear();
        self.linked.machines.clear();
        self.linked.configs.clear();
        self.linked.scratch_roots.clear();
        self.linked.chat_env = None;
        self.linked.chat_connection = None;
        reload
    }

    /// Whether a linked environment other than `primary_id` lists `thread_id`: in the merged
    /// list, or in a saved shell before the primary shell merges them.
    pub(super) fn thread_of_linked_environment(
        &self,
        thread_id: &str,
        primary_id: Option<&str>,
    ) -> bool {
        self.linked_environment_of_thread(thread_id)
            .is_some_and(|environment| Some(environment) != primary_id)
            || self.linked.shells.iter().any(|(environment, shell)| {
                Some(environment) != primary_id && shell.find_thread(thread_id).is_some()
            })
    }

    /// What the launch read of the saved linked snapshots.
    pub(super) fn linked_load_stats(&self) -> LinkedLoadStats {
        self.linked.load_stats
    }

    /// A new primary connection starts: until its shell synchronizes, only the linked
    /// environments the user looks at connect ([`Self::linked_foreground`]), so the primary's
    /// connection and shell do not compete with every other machine's. The rest connect once it
    /// synchronized, once it fails or reconnects, or after [`BACKGROUND_HOLD_LIMIT`].
    pub(super) fn hold_background_linked(&mut self, cx: &mut Context<'_, Self>) {
        self.linked.background_holds = self.linked.background_holds.wrapping_add(1);
        let hold = self.linked.background_holds;
        self.linked.background_hold = Some(hold);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BACKGROUND_HOLD_LIMIT).await;
            let _ = this.update(cx, |app, cx| {
                if app.linked.background_hold == Some(hold) {
                    app.release_background_linked(cx);
                }
            });
        })
        .detach();
    }

    /// Ends the hold, if any: the linked environments that waited connect now, after the
    /// current update.
    pub(super) fn release_background_linked(&mut self, cx: &mut Context<'_, Self>) {
        if self.linked.background_hold.take().is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let _ = this.update(cx, |app, cx| app.sync_linked_environments(cx));
        })
        .detach();
    }

    /// The linked environments that connect even while the hold lasts: the one the shown (or
    /// restored) thread lists on, a subagent the user clicked, the Tasks panel's agent page.
    fn linked_foreground(&self) -> HashSet<String> {
        let mut wanted = HashSet::new();
        if let Some(pending) = &self.linked.pending_child {
            wanted.insert(pending.environment.clone());
        }
        if let Some(thread) = self.task_agent_thread()
            && let Some(environment) = self.task_agent_environment(thread)
        {
            wanted.insert(environment.to_owned());
        }
        let primary = self.primary_environment_id();
        // The machine the open draft was put on.
        if let Some(machine) = self.draft.as_ref().and_then(|d| d.machine.as_ref())
            && machine.server_id != primary
        {
            wanted.insert(machine.server_id.clone());
        }
        for thread in [
            &self.layout.selected_thread_id,
            &self.pending_restore_thread_id,
        ]
        .into_iter()
        .flatten()
        {
            let owner = self
                .linked_environment_of_thread(thread)
                .map(str::to_owned)
                .or_else(|| {
                    // Before the merge names it: the saved shell that lists it.
                    self.linked
                        .shells
                        .iter()
                        .find(|(environment, shell)| {
                            *environment != primary && shell.find_thread(thread).is_some()
                        })
                        .map(|(environment, _)| environment.to_owned())
                });
            wanted.extend(owner.filter(|owner| *owner != primary));
        }
        wanted
    }

    /// Of the environments `planned` names, those that connect now (all, unless held).
    fn admitted_linked(&self, planned: &[String]) -> Vec<String> {
        let foreground = self
            .linked
            .background_hold
            .is_some()
            .then(|| self.linked_foreground());
        planned
            .iter()
            .filter(|id| {
                foreground
                    .as_ref()
                    .is_none_or(|wanted| wanted.contains(*id))
            })
            .cloned()
            .collect()
    }

    /// Test helper: which of `planned` would connect now.
    #[cfg(test)]
    pub(crate) fn admitted_linked_for_test(&self, planned: &[&str]) -> Vec<String> {
        let planned: Vec<String> = planned.iter().map(|id| (*id).to_owned()).collect();
        self.admitted_linked(&planned)
    }

    /// Brings the linked connections in line with the Orbit fleet. Call after the fleet or the
    /// primary connection changed.
    pub(super) fn sync_linked_environments(&mut self, cx: &mut Context<'_, Self>) {
        if self.apply_unlisted_environments() {
            cx.notify();
        }
        let linking_enabled = self.linking_enabled();
        let primary_id = self.primary_environment_id();
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        let now = now_ms();
        let plan = if linking_enabled {
            self.linked_plan(&targets, &primary_id, &saved, now)
        } else {
            Default::default()
        };

        // The primary environment is listed by its own connection.
        let mut changed = linking_enabled && self.linked.shells.remove(&primary_id);
        changed |= self.drop_unwanted_linked(&plan.disconnect);
        let verdict = self.orbit.sessions.reconcile_gone(
            self.linked
                .shells
                .environments()
                .into_iter()
                .map(|environment| environment.id),
            &self.linked.settings.instances,
            &targets,
            self.orbit.fleet.instance_environment_ids.as_ref(),
            &self.linked.missing_since_ms,
            now,
        );
        self.linked.missing_since_ms = verdict.missing_since_ms;
        for environment_id in &verdict.gone {
            if let Some(set) = self.linked.set.as_mut() {
                set.disconnect(environment_id);
                self.stop_engine(environment_id);
            }
            changed |= self.linked.shells.remove(environment_id);
            self.linked.statuses.remove(environment_id);
            self.linked.freshly_paired.remove(environment_id);
            self.forget_connection(Some(environment_id));
            self.linked.dirty.remove(environment_id);
            self.linked.saved_at.remove(environment_id);
            self.linked.settings.disabled.remove(environment_id);
            self.linked.settings.instances.remove(environment_id);
            self.linked.pair_failures.remove(environment_id);
            self.linked.pairing.remove(environment_id);
            self.linked.freshly_paired.remove(environment_id);
            if let Some(store) = &self.linked.store {
                store.remove_shell(environment_id);
            }
        }
        if !verdict.gone.is_empty() {
            self.linked.save_settings();
            self.orbit.persist_sessions();
        }
        let connect = self.admitted_linked(&plan.connect);
        self.reconnect_saved_linked(&targets, &connect, now, cx);
        for environment_id in &self.admitted_linked(&plan.pair) {
            let Some(target) = targets.iter().find(|t| &t.server_id == environment_id) else {
                continue;
            };
            self.pair_linked(environment_id.clone(), target.label.clone(), cx);
        }
        if changed {
            self.remerge_linked_shells();
        }
        for environment_id in &verdict.gone {
            changed |= self.forget_unlisted_thread_on(environment_id);
        }
        if changed {
            self.sync_chat(cx);
            cx.notify();
        }
        self.sync_device_fleet(cx);
        self.advance_draft_machine(cx);
    }

    /// Reconnects the saved environments the plan names. Each opens only once the Hub confirms
    /// its held session ([`crate::orbit_sync::orbit_confirmed_connect`]); its saved bearer opens
    /// nothing. One whose last reads failed waits out its backoff.
    fn reconnect_saved_linked(
        &mut self,
        targets: &[conn_desktop::orbit::OrbitServerTarget],
        connect: &[String],
        now: i64,
        cx: &mut Context<'_, Self>,
    ) {
        for environment_id in connect {
            let Some(target) = targets.iter().find(|t| &t.server_id == environment_id) else {
                continue;
            };
            if self
                .linked
                .pair_failures
                .get(environment_id)
                .is_some_and(|failure| failure.retry_at_ms > now)
            {
                continue;
            }
            self.pair_linked(environment_id.clone(), target.label.clone(), cx);
        }
    }

    /// Test helper: plans the linked environments as a fleet sync does and reconnects the saved
    /// ones it names. Returns those names.
    #[cfg(test)]
    pub(crate) fn reconnect_planned_for_test(&mut self, cx: &mut Context<'_, Self>) -> Vec<String> {
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        let now = now_ms();
        let plan = self.linked_plan(&targets, &self.primary_environment_id(), &saved, now);
        self.reconnect_saved_linked(&targets, &plan.connect, now, cx);
        plan.connect
    }

    /// Drops the environments the plan no longer wants: a pairing still reading is dropped, which
    /// stops its read, and a held connection disconnects. Returns whether a shell went.
    fn drop_unwanted_linked(&mut self, disconnect: &[String]) -> bool {
        let mut changed = false;
        for environment_id in disconnect {
            if self.linked.pairing.remove(environment_id).is_some() {
                // The read stopped before it answered: it is no attempt to wait out, so the
                // environment, listed again, reads a new session at once. A failure's backoff
                // stays.
                self.linked.pair_attempted_at_ms.remove(environment_id);
                continue;
            }
            if let Some(set) = self.linked.set.as_mut() {
                set.disconnect(environment_id);
                self.stop_engine(environment_id);
            }
            self.linked.statuses.remove(environment_id);
            self.linked.freshly_paired.remove(environment_id);
            self.forget_connection(Some(environment_id));
            // An asleep or unreachable environment keeps listing its saved threads; one the user
            // switched off does not list at all.
            if !self.linked.settings.is_enabled(environment_id) {
                changed |= self.linked.shells.remove(environment_id);
            }
        }
        changed
    }

    /// Test helper: drops what the planner no longer wants, as `sync_linked_environments` does
    /// with Orbit sync on (it is off in tests), e.g. after a fleet update.
    #[cfg(test)]
    pub(crate) fn drop_unplanned_for_test(&mut self) {
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        let plan = self.linked_plan(&targets, &self.primary_environment_id(), &saved, now_ms());
        if self.drop_unwanted_linked(&plan.disconnect) {
            self.remerge_linked_shells();
        }
    }

    /// Every server the Orbit fleet lists: Nodes, then Instances.
    fn linked_targets(&self) -> Vec<conn_desktop::orbit::OrbitServerTarget> {
        self.orbit
            .fleet
            .nodes
            .iter()
            .chain(self.orbit.fleet.instances.iter())
            .cloned()
            .collect()
    }

    /// What [`plan_linked_environments`] says to connect, pair and drop now.
    fn linked_plan(
        &self,
        targets: &[conn_desktop::orbit::OrbitServerTarget],
        primary_id: &str,
        saved: &HashSet<String>,
        now: i64,
    ) -> conn_desktop::orbit::linked::LinkedPlan {
        let mut held: HashSet<String> = self
            .linked
            .set
            .as_ref()
            .map(|set| set.environment_ids().into_iter().collect())
            .unwrap_or_default();
        held.extend(self.linked.pairing.keys().cloned());
        let opt_in: HashSet<String> = self.linked.settings.instances.iter().cloned().collect();
        let disabled: HashSet<String> = self.linked.settings.disabled.iter().cloned().collect();
        let demand = self.linked_demand();
        let pair_attempted_at_ms = self.pair_waits();
        plan_linked_environments(&LinkedPlanInput {
            targets,
            primary_id: Some(primary_id),
            saved,
            held: &held,
            pair_attempted_at_ms: &pair_attempted_at_ms,
            instance_opt_in: &opt_in,
            disabled: &disabled,
            demand: Some(&demand),
            now_ms: now,
        })
    }

    /// Test helper: the environments the planner would pair with now.
    #[cfg(test)]
    pub(crate) fn planned_pairings_for_test(&self) -> Vec<String> {
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        self.linked_plan(&targets, &self.primary_environment_id(), &saved, now_ms())
            .pair
    }

    /// Records a linked environment's connection status; a subagent waiting for it opens once
    /// it is connected.
    fn linked_status_changed(
        &mut self,
        environment_id: String,
        status: ConnectionStatus,
        cx: &mut Context<'_, Self>,
    ) {
        let connected = matches!(status, ConnectionStatus::Connected);
        if connected {
            self.linked.pair_failures.remove(&environment_id);
            self.linked.pair_attempted_at_ms.remove(&environment_id);
            self.linked.freshly_paired.remove(&environment_id);
        }
        self.watch_linked_status(&environment_id, &status, cx);
        self.linked.statuses.insert(environment_id.clone(), status);
        if connected
            && let (Some(pending), Some((clicked, at))) =
                (&self.linked.pending_child, &self.linked.child_click)
            && pending.environment == environment_id
            && pending.thread_id == *clicked
        {
            conn_client::perf_log!(
                "app.child_connected thread={clicked} environment={environment_id} +{:.1}ms",
                at.elapsed().as_secs_f64() * 1000.0
            );
        }
        if connected {
            self.open_pending_child(&environment_id, cx);
        }
    }

    /// Retrieves the held session for `environment_id`, then connects with it.
    fn pair_linked(&mut self, environment_id: String, label: String, cx: &mut Context<'_, Self>) {
        self.linked
            .pair_attempted_at_ms
            .insert(environment_id.clone(), now_ms());
        let generation = self.connection_gen;
        self.linked.pair_attempts = self.linked.pair_attempts.wrapping_add(1);
        let attempt = self.linked.pair_attempts;
        let task = crate::live::RT.spawn(crate::orbit_sync::orbit_confirmed_connect(
            environment_id.clone(),
        ));
        // Replacing an older pairing of this environment drops it, which stops its read.
        self.linked.pairing.insert(
            environment_id.clone(),
            PendingPairing {
                attempt,
                read: task.abort_handle(),
            },
        );
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |app, cx| {
                // A read whose pairing was dropped or replaced since settles nothing: not the
                // session store, the backoff, the connection or a newer pairing of the same
                // environment.
                if app
                    .linked
                    .pairing
                    .get(&environment_id)
                    .is_none_or(|pending| pending.attempt != attempt)
                {
                    return;
                }
                app.linked.pairing.remove(&environment_id);
                if app.connection_gen != generation {
                    return;
                }
                let (http_base_url, bearer) = match outcome {
                    Ok(Ok(plan)) => plan.into_parts(),
                    Ok(Err(err)) => {
                        // A refusal ends the Tasks panel's agent page on this machine for good.
                        app.task_agent_session_refused(&environment_id, &err, cx);
                        app.pairing_failed(&environment_id, &label, &err.to_string(), cx);
                        return;
                    }
                    Err(err) => {
                        let err = format!("the pairing task failed: {err}");
                        app.pairing_failed(&environment_id, &label, &err, cx);
                        return;
                    }
                };
                app.orbit.sessions.record_linked_bearer(
                    environment_id.clone(),
                    http_base_url.to_string(),
                    label.clone(),
                    bearer.clone(),
                );
                if app
                    .orbit
                    .fleet
                    .find_by_server_id(&environment_id)
                    .is_some_and(conn_desktop::orbit::OrbitServerTarget::is_instance)
                {
                    app.orbit
                        .sessions
                        .instance_server_ids
                        .insert(environment_id.clone());
                } else {
                    app.orbit
                        .sessions
                        .instance_server_ids
                        .remove(&environment_id);
                }
                app.orbit.persist_sessions();
                app.connect_linked(
                    environment_id,
                    label,
                    ServerConfig {
                        http_base_url,
                        credential: Credential::Bearer(bearer),
                    },
                    true,
                    cx,
                );
                app.remerge_linked_shells();
                app.sync_chat(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The pairing attempt times the planner waits on: each environment's last attempt, and for
    /// one whose pairings keep failing, the time its backoff ends. The planner waits
    /// [`LINKED_PAIRING_RETRY_MS`] after an attempt, so a backoff ending at `retry_at_ms` reads
    /// as an attempt that long before it.
    fn pair_waits(&self) -> HashMap<String, i64> {
        let mut waits = self.linked.pair_attempted_at_ms.clone();
        for (environment, failure) in &self.linked.pair_failures {
            waits.insert(
                environment.clone(),
                failure.retry_at_ms.saturating_sub(LINKED_PAIRING_RETRY_MS),
            );
        }
        waits
    }

    /// Notes a failed pairing of `environment_id`: backs off before the next one
    /// ([`PairFailure`]), logs it unless it repeats the last failure, and ends a subagent open
    /// that waited for it. Nothing else changes, so the window does not draw again.
    fn pairing_failed(
        &mut self,
        environment_id: &str,
        label: &str,
        error: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let failure = self
            .linked
            .pair_failures
            .entry(environment_id.to_owned())
            .or_default();
        let (wait_ms, log) = failure.record(error, now_ms());
        let attempts = failure.attempts;
        if log {
            eprintln!(
                "linked environment {label}: pairing failed: {error} (attempt {attempts}; next in {}s)",
                wait_ms / 1000
            );
        }
        self.fail_pending_child_of(
            environment_id,
            format!("Couldn’t connect to {label}: {error}"),
            cx,
        );
        self.advance_draft_machine(cx);
        // Plan again once the wait is over; a fleet or profile refresh before then plans too,
        // and the planner holds the pairing back until the wait ends.
        let generation = self.connection_gen;
        let environment = environment_id.to_owned();
        let wait = Duration::from_millis(u64::try_from(wait_ms).unwrap_or(0));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                let due = app
                    .linked
                    .pair_failures
                    .get(&environment)
                    .is_some_and(|failure| failure.attempts == attempts);
                if app.connection_gen == generation && due {
                    app.sync_linked_environments(cx);
                }
            });
        })
        .detach();
    }

    /// Test helper: a failed pairing of `environment_id`, as a mint that failed reports it.
    /// Returns when the next pairing may start.
    #[cfg(test)]
    pub(crate) fn pairing_failed_for_test(
        &mut self,
        environment_id: &str,
        error: &str,
        cx: &mut Context<'_, Self>,
    ) -> Option<i64> {
        // As `pair_linked` records it before the mint.
        self.linked
            .pair_attempted_at_ms
            .insert(environment_id.to_owned(), now_ms());
        self.pairing_failed(environment_id, environment_id, error, cx);
        self.linked
            .pair_failures
            .get(environment_id)
            .map(|failure| failure.retry_at_ms)
    }

    /// Test helper: the pairing wait the planner reads for `environment_id`.
    #[cfg(test)]
    pub(crate) fn pair_wait_for_test(&self, environment_id: &str) -> Option<i64> {
        self.pair_waits().get(environment_id).copied()
    }

    /// Test helper: whether a held-session read for `environment_id` is in flight.
    #[cfg(test)]
    pub(crate) fn pairing_for_test(&self, environment_id: &str) -> bool {
        self.linked.pairing.contains_key(environment_id)
    }

    /// Test helper: how many pairings of `environment_id` failed in a row, if any.
    #[cfg(test)]
    pub(crate) fn pair_failures_for_test(&self, environment_id: &str) -> Option<u32> {
        self.linked
            .pair_failures
            .get(environment_id)
            .map(|failure| failure.attempts)
    }

    /// Test helper: pairs `environment_id` through `pair_linked` when the planner plans that
    /// pairing now, as `sync_linked_environments` does with Orbit sync on (it is off in tests).
    /// Returns whether it started.
    #[cfg(test)]
    pub(crate) fn pair_planned_for_test(
        &mut self,
        environment_id: &str,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self
            .planned_pairings_for_test()
            .iter()
            .any(|id| id == environment_id)
        {
            return false;
        }
        let Some(target) = self
            .linked_targets()
            .into_iter()
            .find(|target| target.server_id == environment_id)
        else {
            return false;
        };
        self.pair_linked(target.server_id, target.label, cx);
        true
    }

    #[cfg(feature = "automation")]
    pub(crate) fn automation_connect_saved(
        &mut self,
        id: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        let session = conn_desktop::orbit::OrbitSessionStore::load_default()
            .sessions
            .remove(id)
            .ok_or_else(|| format!("Missing saved environment {id}"))?;
        // A saved environment opens only with the held session the Hub confirms now.
        self.pair_linked(id.to_owned(), session.label, cx);
        Ok(())
    }

    /// Connects `environment_id` because the user put a draft on it: at once, even after a
    /// failed attempt, and only when the planner wants that environment, so a link the user
    /// turned off, or a machine Orbit no longer lists, is never contacted.
    pub(super) fn connect_for_draft(&mut self, environment_id: &str, cx: &mut Context<'_, Self>) {
        if environment_id == self.primary_environment_id()
            || self.linked_connection(environment_id).is_some()
            || self.linked.pairing.contains_key(environment_id)
            || !self.can_pair_linked(environment_id)
        {
            return;
        }
        self.linked.pair_attempted_at_ms.remove(environment_id);
        self.linked.pair_failures.remove(environment_id);
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        let plan = self.linked_plan(&targets, &self.primary_environment_id(), &saved, now_ms());
        if plan
            .pair
            .iter()
            .chain(&plan.connect)
            .any(|id| id == environment_id)
            && let Some(target) = targets.into_iter().find(|t| t.server_id == environment_id)
        {
            self.pair_linked(target.server_id, target.label, cx);
        }
    }

    /// How a machine's own connection stands here, whatever Orbit says of it.
    pub(super) fn connection_state(&self, environment_id: &str) -> crate::chat::MachineState {
        use crate::chat::MachineState;
        let primary = environment_id == self.primary_environment_id();
        if !primary && !self.linked.settings.is_enabled(environment_id) {
            return MachineState::TurnedOff;
        }
        if !primary && self.linked.pairing.contains_key(environment_id) {
            return MachineState::Connecting;
        }
        let (status, held) = if primary {
            (self.status.as_ref(), self.connection.is_some())
        } else {
            (
                self.linked.statuses.get(environment_id),
                self.linked_connection(environment_id).is_some(),
            )
        };
        match status {
            Some(ConnectionStatus::Connected) if held => MachineState::Ready,
            Some(ConnectionStatus::Reconnecting { .. }) if held => MachineState::Offline,
            Some(ConnectionStatus::Failed(_)) => MachineState::Failed,
            _ if held => MachineState::Connecting,
            _ if self.linked.pair_failures.contains_key(environment_id) => MachineState::Failed,
            _ => MachineState::NotConnected,
        }
    }

    fn can_pair_linked(&self, environment_id: &str) -> bool {
        #[cfg(test)]
        if crate::orbit_sync::held_session_hub::has_script(environment_id) {
            return true;
        }
        let _ = environment_id;
        self.linking_enabled()
    }

    /// Re-plans and immediately pairs `environment_id` after its cached bearer was evicted by an
    /// auth rejection, rather than leaving it disconnected until the next fleet change.
    fn repair_linked_environment(&mut self, environment_id: &str, cx: &mut Context<'_, Self>) {
        if !self.can_pair_linked(environment_id) {
            return;
        }
        let saved: HashSet<String> = self.orbit.sessions.sessions.keys().cloned().collect();
        let targets = self.linked_targets();
        let plan = self.linked_plan(&targets, &self.primary_environment_id(), &saved, now_ms());
        if !plan.pair.iter().any(|id| id == environment_id) {
            return;
        }
        let Some(target) = targets.into_iter().find(|t| t.server_id == environment_id) else {
            return;
        };
        self.pair_linked(target.server_id, target.label, cx);
    }

    fn connect_linked(
        &mut self,
        environment_id: String,
        label: String,
        config: ServerConfig,
        freshly_paired: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.linked.set.is_none() {
            let (set, events) = EnvironmentSet::new(crate::live::RT.handle());
            self.linked.set = Some(set);
            self.linked.set_epoch += 1;
            let owner = self.linked_pump_owner();
            self.pump_linked_events(events, owner, cx);
        }
        if freshly_paired {
            self.linked.freshly_paired.insert(environment_id.clone());
        } else {
            self.linked.freshly_paired.remove(&environment_id);
        }
        self.linked
            .urls
            .insert(environment_id.clone(), config.http_base_url.to_string());
        self.linked.shells.ensure(&environment_id, &label);
        let device_name = self.device_name();
        let Some(set) = self.linked.set.as_mut() else {
            return;
        };
        self.linked.statuses.remove(&environment_id);
        // Its threads' agents drive their panels here too (`startAgentPanelRequests`
        // follows every connected environment).
        // Stop on 401/403 handshakes so a revoked bearer ends with Failed and triggers re-pairing
        // instead of retrying the dead bearer indefinitely.
        let connection = set.connect_with_options(
            EnvironmentTarget {
                environment_id: environment_id.clone(),
                label,
                config,
            },
            StartOptions {
                stop_on_auth_rejection: true,
                ..StartOptions::default()
            },
        );
        connection.set_hosts_agent_tabs(crate::runtime_warmup::hosts_agent_tabs());
        super::handover_flow::serve_agent_panels(&connection, device_name);
        self.start_engine(&environment_id, connection, cx);
    }

    /// Which primary connection and which [`EnvironmentSet`] a pump serves now.
    fn linked_pump_owner(&self) -> LinkedPumpOwner {
        LinkedPumpOwner {
            connection_gen: self.connection_gen,
            set_epoch: self.linked.set_epoch,
        }
    }

    /// Test helper: the owner a pump started now would carry.
    #[cfg(test)]
    pub(crate) fn linked_pump_owner_for_test(&self) -> LinkedPumpOwner {
        self.linked_pump_owner()
    }

    /// Applies a batch a pump of `owner` drained, unless the primary connection switched or the
    /// set it served was replaced since: then the batch, held across the pump's wait, belongs to
    /// connections that are gone, and the pump stops. Returns whether the pump goes on.
    pub(crate) fn apply_pumped_linked_batch(
        &mut self,
        owner: LinkedPumpOwner,
        events: Vec<EnvironmentEvent>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if owner != self.linked_pump_owner() {
            return false;
        }
        self.apply_linked_batch(events, cx);
        true
    }

    fn pump_linked_events(
        &mut self,
        mut events: tokio::sync::mpsc::Receiver<EnvironmentEvent>,
        owner: LinkedPumpOwner,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut last_batch: Option<Instant> = None;
            while let Some(first) = events.recv().await {
                // A flood of events from busy environments waits out the rest of the gap since
                // the last batch, then drains into one batch, so the main thread merges, syncs
                // and draws at most once per gap instead of once per wake.
                if let Some(wait) = last_batch
                    .map(|at| LINKED_BATCH_INTERVAL.saturating_sub(at.elapsed()))
                    .filter(|wait| !wait.is_zero())
                {
                    cx.background_executor().timer(wait).await;
                }
                let mut batch = vec![first];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let alive = this
                    .update(cx, |app, cx| {
                        app.apply_pumped_linked_batch(owner, batch, cx)
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
                last_batch = Some(Instant::now());
            }
        })
        .detach();
    }

    /// Applies one batch of the linked connections' events, then catches up once with what it
    /// changed ([`Self::finish_linked_batch`]).
    pub(crate) fn apply_linked_batch(
        &mut self,
        events: Vec<EnvironmentEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        let mut batch = LinkedBatch {
            full_merges_before: self.linked.merges.full,
            ..LinkedBatch::default()
        };
        for event in events {
            self.apply_linked_event(event, &mut batch, cx);
        }
        self.finish_linked_batch(batch, cx);
    }

    /// Catches up with one batch of linked events, doing only what its changes need:
    ///
    /// - no shell change and nothing on screen: nothing, not even a redraw;
    /// - shell changes that leave the open thread alone: the merged shell updates, the threads
    ///   kept open follow ([`Self::sync_open_threads`], for the sidebar's agent parents), and the
    ///   window draws again. The chat and the right panel are not synced again;
    /// - a change to the open thread, its parent or children, the projects or the merge, or an
    ///   event the window shows: the whole chat sync, as before.
    fn finish_linked_batch(&mut self, batch: LinkedBatch, cx: &mut Context<'_, Self>) {
        let LinkedBatch {
            changes,
            shows,
            titles_changed,
            full_merges_before,
        } = batch;
        self.linked.batches.batches += 1;
        let shells_changed = !changes.is_empty();
        let projects_changed = changes.iter().any(|(_, change)| change.projects_changed);
        let changed_threads: Vec<String> = changes
            .iter()
            .flat_map(|(_, change)| change.threads_changed.iter().cloned())
            .collect();
        self.settle_linked_changes(changes, cx);
        self.advance_draft_machine(cx);
        self.schedule_linked_shell_save(cx);
        // Counted from before the events applied: a server config naming a new environment id
        // merges again while it applies, and can move which descendants ask the open thread.
        let remerged = self.linked.merges.full != full_merges_before;
        if titles_changed || remerged {
            self.invalidate_thread_directory();
        }
        let chat = shows
            || projects_changed
            || remerged
            || changed_threads
                .iter()
                .any(|id| self.linked_change_reaches_chat(id))
            || (shells_changed && self.child_approvals_moved());
        let subagents_changed = std::mem::take(&mut self.threads.subagents_changed);
        let probe_settled = std::mem::take(&mut self.threads.probe_settled);
        if subagents_changed {
            self.schedule_work_demand(cx);
        }
        if chat {
            if subagents_changed || probe_settled {
                self.sync_open_threads(cx);
            }
            self.linked.batches.chat_syncs += 1;
            self.linked.batches.redraws += 1;
            self.sync_chat(cx);
            cx.notify();
            return;
        }
        if shells_changed {
            // Thread link chips read every title: rescanned only after one came, went or
            // changed ([`Self::thread_directory_stale`]).
            self.sync_thread_directory(cx);
            // A parent whose agents started or stopped elsewhere in the list opens or closes
            // its projection for the sidebar's badges.
            self.sync_open_threads(cx);
            self.linked.batches.redraws += 1;
            cx.notify();
        } else if subagents_changed {
            // A background parent's live subagents changed (held or non-held engine stream):
            // update watched/nested streams and redraw the visible sidebar without changing focus.
            self.sync_open_threads(cx);
            if self.layout.sidebar_open {
                self.linked.batches.redraws += 1;
                cx.notify();
            }
        } else if probe_settled {
            self.sync_open_threads(cx);
        }
    }

    /// Whether a change to the merged shell's thread `id` reaches the chat or the right panel:
    /// it is the open thread or an ancestor of it, a descendant of it at any depth (its subagent
    /// cards and approvals), a thread waiting to open, a thread whose title the annotation
    /// popover and pins show as a claim holder, or it left the list (its parent can no longer
    /// be told).
    fn linked_change_reaches_chat(&self, id: &str) -> bool {
        let selected = self.layout.selected_thread_id.as_deref();
        if selected == Some(id)
            || self.pending_open_thread.as_deref() == Some(id)
            || self.child_approvals.holds(id)
            || self.holds_shown_claim(id)
        {
            return true;
        }
        if self.shell.find_thread(id).is_none() {
            return true;
        }
        let Some(selected) = selected else {
            return false;
        };
        self.descends_from(id, selected) || self.descends_from(selected, id)
    }

    /// Whether `ancestor` is up the chain of `id`'s parents, as the shell links them: the parent
    /// a subagent or side chat names, or the thread that delegated a task.
    fn descends_from(&self, id: &str, ancestor: &str) -> bool {
        let mut seen: HashSet<&str> = HashSet::from([id]);
        let mut current = id;
        while let Some(thread) = self.shell.find_thread(current) {
            let parents = [
                thread.lineage.parent_thread_id.as_deref(),
                self.shell.agent_parent_id(thread),
                thread
                    .delegated_from
                    .as_ref()
                    .map(|from| from.thread_id.as_str()),
            ];
            if parents.contains(&Some(ancestor)) {
                return true;
            }
            let Some(next) = parents.into_iter().flatten().next() else {
                return false;
            };
            if !seen.insert(next) {
                return false;
            }
            current = next;
        }
        false
    }

    /// Whether the open thread's descendants asking for approval differ from the ones the chat
    /// holds open, by the rules of [`conn_state::ShellState::child_approval_threads`]: a
    /// grandchild that starts asking must subscribe now, whatever row changed.
    fn child_approvals_moved(&self) -> bool {
        let wanted: HashSet<String> = match self.layout.selected_thread_id.as_deref() {
            Some(selected) if self.draft.is_none() => self
                .shell
                .child_approval_threads(selected)
                .into_iter()
                .map(|child| child.id)
                .collect(),
            _ => HashSet::new(),
        };
        let open: HashSet<&str> = self.child_approvals.open_children().collect();
        wanted.len() != open.len() || wanted.iter().any(|id| !open.contains(id.as_str()))
    }

    /// Whether `environment`'s provider catalog feeds the open chat: it is the open thread's
    /// environment, or one a subagent card of the open thread reads its child's driver from,
    /// by the rules [`Self::subagent_children`] applies.
    fn environment_feeds_open_chat(&self, environment: &str) -> bool {
        if self.context_environment().as_deref() == Some(environment) {
            return true;
        }
        let Some(selected) = self
            .layout
            .selected_thread_id
            .as_deref()
            .filter(|_| self.draft.is_none())
        else {
            return false;
        };
        let Some(thread) = self.thread(selected) else {
            return false;
        };
        let primary = self.primary_environment_id();
        let parent_environment = self.linked_environment_of_thread(selected);
        let feeds = std::cell::Cell::new(false);
        crate::chat::subagent_children(thread, |_, remote_environment| {
            let wanted = match remote_environment {
                Some(remote) => (remote != primary).then_some(remote),
                None => parent_environment,
            };
            if wanted == Some(environment) {
                feeds.set(true);
            }
            None
        });
        feeds.get()
    }

    /// Marks the thread link directory stale: a thread came, went, took another title or moved
    /// to another environment.
    pub(super) fn invalidate_thread_directory(&mut self) {
        self.linked.directory = None;
    }

    /// Whether the thread link directory must be scanned again: something marked it stale, the
    /// merged shell was replaced, or which environment a thread lives on moved (the primary's
    /// ids, a thread opened before its row, the Tasks agent page). Records the current state, so
    /// the next call says no until one of those changes again. An update that only reorders the
    /// list says no.
    pub(super) fn thread_directory_stale(&mut self, primary: &[String]) -> bool {
        let key = DirectoryKey {
            threads_at: self.shell.threads.as_ptr() as usize,
            threads: self.shell.threads.len(),
            primary: primary.to_vec(),
            opened: self
                .linked
                .opened_thread
                .as_ref()
                .map(|open| (open.id.clone(), open.linked_environment.clone())),
            task_agent: self.task_agent_thread().map(|thread| {
                (
                    thread.to_owned(),
                    self.task_agent_environment(thread).map(str::to_owned),
                )
            }),
        };
        if self.linked.directory.as_ref() == Some(&key) {
            return false;
        }
        self.linked.directory = Some(key);
        self.linked.directory_scans += 1;
        true
    }

    /// Notes a primary shell item before it applies: one that adds, removes or renames a thread
    /// marks the thread link directory stale. An update that only moves a row does not.
    pub(super) fn note_primary_shell_item(&mut self, item: &conn_state::ShellStreamItem) {
        use conn_contract::OrchestrationV2ShellStreamItem as Item;
        use conn_contract::OrchestrationV2ShellStreamItemThreadRemovedLocation as Location;
        let stale = match item {
            Item::ThreadUpdated(updated) => {
                let place = match updated.location {
                    Location::Active => &self.shell.threads,
                    Location::Archive => &self.shell.archived_threads,
                };
                place
                    .iter()
                    .find(|t| t.id == updated.thread.id)
                    .is_none_or(|held| held.title != updated.thread.title)
            }
            Item::ThreadRemoved(_) | Item::Snapshot(_) => true,
            _ => false,
        };
        if stale {
            self.invalidate_thread_directory();
        }
    }

    /// Test helper: how often the thread link directory was scanned.
    #[cfg(test)]
    pub(crate) fn directory_scans_for_test(&self) -> u64 {
        self.linked.directory_scans
    }

    /// Test helper: the generation of the connection held for `environment_id`.
    #[cfg(test)]
    pub(crate) fn linked_generation_for_test(&self, environment_id: &str) -> Option<u64> {
        self.linked.set.as_ref()?.generation(environment_id)
    }

    /// Test helper: how linked event batches caught up.
    #[cfg(test)]
    pub(crate) fn linked_batch_counts_for_test(&self) -> LinkedBatchCounts {
        self.linked.batches
    }

    /// Whether applying `item` to `owner`'s shell would change what it lists: a thread update
    /// equal to the copy it holds in the same place changes nothing. Returns whether it changes
    /// anything, and whether a thread came, went or took another title.
    fn linked_item_effect(&self, owner: &str, item: &conn_state::ShellStreamItem) -> (bool, bool) {
        use conn_contract::OrchestrationV2ShellStreamItem as Item;
        match item {
            Item::ThreadUpdated(updated) => {
                let Some(shell) = self.linked.shell_for_cache(owner) else {
                    return (true, true);
                };
                let place = match updated.location {
                    conn_contract::OrchestrationV2ShellStreamItemThreadRemovedLocation::Active => {
                        &shell.threads
                    }
                    conn_contract::OrchestrationV2ShellStreamItemThreadRemovedLocation::Archive => {
                        &shell.archived_threads
                    }
                };
                match place.iter().find(|t| t.id == updated.thread.id) {
                    Some(held) => (*held != updated.thread, held.title != updated.thread.title),
                    None => (true, true),
                }
            }
            Item::ThreadRemoved(_) | Item::Snapshot(_) => (true, true),
            _ => (true, false),
        }
    }

    /// Applies one event of a linked environment's connection into `batch`.
    fn apply_linked_event(
        &mut self,
        event: EnvironmentEvent,
        batch: &mut LinkedBatch,
        cx: &mut Context<'_, Self>,
    ) {
        let EnvironmentEvent {
            environment_id,
            generation,
            event,
        } = event;
        // An event of a connection that was dropped, or replaced by another connection to the
        // same environment, while it waited in the channel or in the batch: an old auth failure
        // must not take the new connection's bearer.
        if !self
            .linked
            .set
            .as_ref()
            .is_some_and(|set| set.is_current(&environment_id, generation))
        {
            return;
        }
        if let ClientEvent::Thread { .. } = &event {
            batch.shows |= self.event_shows(&event);
        }
        match event {
            ClientEvent::Status(status) => {
                // Settings and the open thread's offline notice show the status; the same status
                // again (a reconnect loop reporting Connecting each try) shows nothing new.
                batch.shows |= self.linked.statuses.get(&environment_id) != Some(&status);
                if matches!(status, ConnectionStatus::Connected) {
                    self.clear_checked_agent_parents_for(&environment_id);
                    self.clear_stream_retries_for_env(Some(&environment_id));
                } else {
                    self.linked_shell_synced(&environment_id, false);
                    if matches!(
                        status,
                        ConnectionStatus::Reconnecting { .. } | ConnectionStatus::Failed(_)
                    ) {
                        self.fail_question_reconciles_for_env(
                            Some(&environment_id),
                            "Connection lost. Try again.",
                            cx,
                        );
                    }
                }
                let mut repair_after_auth_failure = false;
                if let ConnectionStatus::Failed(message) = &status
                    && super::connection::is_auth_failure(
                        self.linked_connection(&environment_id).as_ref(),
                        message,
                    )
                {
                    // The stored token no longer works: evict it and drop the rejected connection.
                    self.orbit.sessions.remove_bearer(&environment_id);
                    self.orbit.persist_sessions();
                    let was_freshly_paired = self.linked.freshly_paired.remove(&environment_id);
                    if let Some(set) = self.linked.set.as_mut() {
                        set.disconnect(&environment_id);
                        self.stop_engine(&environment_id);
                    }
                    if was_freshly_paired {
                        // The freshly-paired bearer itself was rejected before connecting: back
                        // off exponentially instead of hot-looping against a rejecting server.
                        let label = self
                            .linked
                            .shells
                            .label(&environment_id)
                            .unwrap_or(&environment_id)
                            .to_owned();
                        self.pairing_failed(&environment_id, &label, message, cx);
                    } else {
                        // A cached or previously-connected bearer was rejected: clear any old
                        // retry cooldown and re-pair immediately if still wanted.
                        self.linked.pair_attempted_at_ms.remove(&environment_id);
                        self.linked.pair_failures.remove(&environment_id);
                        repair_after_auth_failure = true;
                    }
                }
                self.linked_status_changed(environment_id.clone(), status, cx);
                if repair_after_auth_failure {
                    self.repair_linked_environment(&environment_id, cx);
                }
            }
            ClientEvent::BearerIssued(token) => {
                let url = self
                    .linked
                    .urls
                    .get(&environment_id)
                    .cloned()
                    .unwrap_or_default();
                let label = self
                    .linked
                    .shells
                    .label(&environment_id)
                    .unwrap_or(&environment_id)
                    .to_owned();
                self.orbit
                    .sessions
                    .record_linked_bearer(environment_id, url, label, token);
                self.orbit.persist_sessions();
                batch.shows = true;
            }
            ClientEvent::Shell(item) => {
                if matches!(
                    item,
                    conn_contract::OrchestrationV2ShellStreamItem::Snapshot(_)
                ) {
                    self.clear_checked_agent_parents_for(&environment_id);
                }
                let synchronized = matches!(
                    item,
                    conn_contract::OrchestrationV2ShellStreamItem::Synchronized(_)
                );
                let Some((change, titles_changed)) =
                    self.apply_linked_shell_item(&environment_id, item)
                else {
                    return;
                };
                if synchronized {
                    self.linked_shell_synced(&environment_id, true);
                    self.schedule_kept(cx);
                    self.schedule_recovered_panel_retry(cx);
                }
                if change.snapshot_required
                    && let Some(connection) = self.linked_connection(&environment_id)
                {
                    connection.subscribe_shell_with_idle_subagents();
                }
                if !change.threads_changed.is_empty() {
                    self.resubscribe_ended_threads();
                    self.schedule_recovered_panel_retry(cx);
                }
                let changed = change.projects_changed || !change.threads_changed.is_empty();
                if !changed {
                    return;
                }
                batch.titles_changed |= titles_changed;
                self.linked.dirty.insert(environment_id.clone());
                batch.changes.push((environment_id, change));
            }
            ClientEvent::Thread {
                thread_id,
                item,
                generation,
            } => {
                let synchronized = matches!(
                    item,
                    conn_contract::OrchestrationV2ThreadStreamItem::Synchronized(_)
                );
                self.apply_thread_item(Some(&environment_id), &thread_id, generation, item);
                if synchronized {
                    self.note_thread_stream_synchronized(
                        Some(&environment_id),
                        &thread_id,
                        generation,
                        cx,
                    );
                }
                if self.task_agent_thread() == Some(thread_id.as_str()) {
                    self.sync_task_agent_chat(cx);
                }
            }
            ClientEvent::ThreadStale {
                thread_id,
                generation,
            } => {
                batch.shows |= self.thread_on_screen(&thread_id);
                self.thread_stale(Some(&environment_id), &thread_id, generation, cx);
            }
            ClientEvent::StreamEnded {
                tag,
                key,
                error,
                generation,
            } => {
                if tag == "orchestration.subscribeThread" {
                    if !self.is_current_thread_generation(Some(&environment_id), &key, generation) {
                        return;
                    }
                    if error
                        .as_deref()
                        .is_some_and(conn_cache::is_thread_not_found_error)
                    {
                        // The thread may be the open one: what opens instead shows.
                        batch.shows = true;
                        self.clear_thread_recovery(Some(&environment_id), &key, cx);
                        self.forget_missing_thread(Some(&environment_id), &key, generation);
                        return;
                    }
                    if self.keeps_stream(&key) {
                        // A refused stream stays down unless it is an actively open thread, which
                        // gets a narrow, bounded backoff retry so plain fallback recovers without
                        // looping against a permanently refusing server.
                        if let Some(error) = error {
                            eprintln!("thread stream {key} ended: {error}");
                            self.handle_thread_stream_error(
                                Some(&environment_id),
                                &key,
                                generation,
                                cx,
                            );
                        } else {
                            self.ended_threads.insert(key);
                            self.resubscribe_ended_threads();
                        }
                    }
                }
            }
            ClientEvent::ServerConfig(event) => {
                let mut machine_changed = false;
                if let conn_contract::ServerConfigStreamEvent::Snapshot(snapshot) = &*event {
                    let before = match machine_kind(&snapshot.config) {
                        Some(kind) => self.linked.machines.insert(environment_id.clone(), kind),
                        None => self.linked.machines.remove(&environment_id),
                    };
                    machine_changed = before.as_ref() != self.linked.machines.get(&environment_id);
                }
                let config = self
                    .linked
                    .configs
                    .entry(environment_id.clone())
                    .or_default();
                let change = std::sync::Arc::make_mut(config).apply(*event);
                if change.config_changed {
                    match config.scratch_workspace_root() {
                        Some(root) => self
                            .linked
                            .scratch_roots
                            .insert(environment_id.clone(), root.to_owned()),
                        None => self.linked.scratch_roots.remove(&environment_id),
                    };
                    // Saved with the shell, for a start before this server answers.
                    if self
                        .linked
                        .shells
                        .set_scratch_root(&environment_id, config.scratch_workspace_root())
                    {
                        self.linked.dirty.insert(environment_id.clone());
                    }
                    self.sync_environment_aliases();
                }
                // The composer and the right panel read the catalog of the open thread's
                // environment, so a change to that one reaches them now.
                if change.any()
                    && self.context_environment().as_deref() == Some(environment_id.as_str())
                {
                    self.push_server_config(cx);
                }
                // The open chat's subagent cards read their drivers from the catalog of each
                // child's environment, cached at the last chat sync: a change there syncs it.
                if change.any() && self.environment_feeds_open_chat(&environment_id) {
                    batch.shows = true;
                }
                // Settings shows the machine and the catalog; an unchanged config draws nothing.
                if change.any() || machine_changed {
                    cx.notify();
                }
            }
            ClientEvent::PanelRequest(request) => {
                if let Some(origin) = self.linked_connection(&environment_id) {
                    self.dispatch_agent_panel_request(
                        request,
                        super::PanelOrigin::Linked(environment_id),
                        super::PanelReply::Server(origin),
                        cx,
                    );
                }
                batch.shows = true;
            }
            ClientEvent::Annotations {
                project_id,
                annotations,
            } => {
                // The composer's banner shows the followed project's queue, pushed on the chat
                // sync: a snapshot the subscription took that changed the queue syncs it. One
                // of another project or environment, or the same queue again, draws nothing.
                if self.annotations == annotations {
                    self.apply_annotation_snapshot(Some(&environment_id), &project_id, annotations);
                } else {
                    let snapshot = annotations.clone();
                    self.apply_annotation_snapshot(Some(&environment_id), &project_id, annotations);
                    batch.shows |= self.annotations == snapshot;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use conn_state::ShellState;
    use conn_state::environments::{LinkedShellSnapshot, LinkedShells};

    use super::*;

    #[test]
    fn a_failing_pairing_waits_twice_as_long_each_time_up_to_the_cap() {
        let waits: Vec<i64> = (1..=10).map(pair_backoff_ms).collect();
        assert_eq!(
            waits,
            vec![
                30_000, 60_000, 120_000, 240_000, 480_000, 960_000, 1_800_000, 1_800_000,
                1_800_000, 1_800_000
            ]
        );
        assert_eq!(pair_backoff_ms(u32::MAX), PAIR_BACKOFF_CAP_MS);
    }

    #[test]
    fn a_repeated_pairing_failure_logs_only_on_each_doubling_or_a_new_error() {
        let mut failure = PairFailure::default();
        let logged: Vec<bool> = (0..9)
            .map(|n| failure.record("conn.pairing_outcome_unknown", n * 1000).1)
            .collect();
        assert_eq!(
            logged,
            vec![true, true, false, true, false, false, false, true, false],
            "attempts 1, 2, 4 and 8"
        );
        assert_eq!(failure.attempts, 9);
        assert_eq!(failure.retry_at_ms, 8000 + PAIR_BACKOFF_CAP_MS);
        let (_, logged) = failure.record(
            "Automatic role convergence and Instance work share a Node",
            9000,
        );
        assert!(logged, "another error logs");
    }

    fn shell_with_a_thread() -> ShellState {
        let project: conn_state::ProjectShell = conn_contract::from_json(serde_json::json!({
            "id": "p-orbit", "title": "Orbit", "workspaceRoot": "/Users/mini/orbit",
            "defaultModelSelection": null, "scripts": [],
            "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
        }))
        .expect("project decodes");
        let thread: conn_state::ThreadShell = conn_contract::from_json(serde_json::json!({
            "createdBy": "user", "creationSource": "web", "id": "t-mini", "projectId": "p-orbit",
            "title": "Map Stalled Orbit Threads and PRs", "providerInstanceId": "claudeAgent",
            "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null,
            "lineage": { "rootThreadId": "t-mini", "parentThreadId": null, "relationshipToParent": null },
            "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": null,
            "activeRunId": null, "status": "idle", "pendingRuntimeRequest": null,
            "latestVisibleMessage": null, "latestUserMessageAt": null,
            "hasActionableProposedPlan": false, "itemCount": 0, "visibleItemCount": 0,
            "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
            "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null
        }))
        .expect("thread decodes");
        let mut shell = ShellState::from_parts(vec![project], vec![thread], Vec::new(), Some(9));
        shell.synchronized = true;
        shell
    }

    /// What the app does between launches: a synced shell is saved, and a fresh run lists it
    /// from the file before any connection exists.
    #[test]
    fn a_synced_shell_is_saved_and_lists_again_on_the_next_launch_without_a_connection() {
        let dir =
            std::env::temp_dir().join(format!("conn-gpui-linked-test-{}", std::process::id()));
        let store = LinkedStore::at(&dir);

        let mut running = LinkedShells::default();
        running.ensure("mini", "mini");
        running.restore("mini", shell_with_a_thread());
        let snapshot = running.snapshot("mini").expect("a shell to save");
        store
            .save_shell(
                &snapshot.environment_id,
                &snapshot.to_json().expect("serializes"),
            )
            .expect("saved");

        let mut next_launch = LinkedShells::default();
        for bytes in store.load_shells() {
            let read = LinkedShellSnapshot::from_json(&bytes).expect("a snapshot");
            next_launch.restore_snapshot(read);
        }
        let merged = next_launch.merged("nick", "nick", &ShellState::default());
        assert!(merged.shell.find_thread("t-mini").is_some());
        assert_eq!(
            merged.origins.thread_environment_label("t-mini"),
            Some("mini")
        );
        assert_eq!(merged.origins.environment_of_thread("t-mini"), "mini");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A linked shell is written at most every 30 seconds, an unsynced one waits, and the quit
    /// writes whatever is still dirty.
    #[gpui_kit::test]
    fn linked_shells_are_written_at_most_every_thirty_seconds_and_at_quit(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::ui_tests::mount_app;

        let dir = tempfile::tempdir().expect("config directory");
        let store = LinkedStore::at(dir.path());
        let (_, app) = mount_app(cx);
        let quit = cx.update(|cx| {
            app.update(cx, |app, _cx| {
                app.linked.store = Some(store.clone());
                app.linked.shells.ensure("mini", "mini");
                app.linked.shells.restore("mini", shell_with_a_thread());
                let writes = |app: &mut ConnMacApp, flush: bool| {
                    app.linked.dirty.insert("mini".to_owned());
                    app.take_linked_shell_writes(flush).len()
                };
                assert_eq!(writes(app, false), 1, "the first change is written");
                assert_eq!(writes(app, false), 0, "a change seconds later waits");
                assert!(
                    app.linked.dirty.contains("mini"),
                    "and is kept for the timer"
                );
                app.linked.saved_at.insert(
                    "mini".to_owned(),
                    Instant::now() - super::SHELL_SAVE_INTERVAL - Duration::from_secs(1),
                );
                assert_eq!(writes(app, false), 1, "written once the interval passed");

                let mut unsynced = shell_with_a_thread();
                unsynced.synchronized = false;
                app.linked.shells.restore("mini", unsynced);
                app.linked.saved_at.clear();
                assert_eq!(
                    writes(app, false),
                    0,
                    "a shell that never synced is not saved"
                );

                app.linked.shells.restore("mini", shell_with_a_thread());
                app.linked
                    .saved_at
                    .insert("mini".to_owned(), Instant::now());
                app.linked.dirty.insert("mini".to_owned());
                app.linked_on_quit()
            })
        });
        use futures::FutureExt as _;
        assert!(
            quit.now_or_never().is_some(),
            "the quit write has no await point"
        );
        let saved = store.load_shells();
        assert_eq!(
            saved.len(),
            1,
            "the quit wrote the shell inside its interval"
        );
        assert!(
            LinkedShellSnapshot::from_json(&saved[0])
                .expect("a snapshot")
                .threads
                .iter()
                .any(|t| t.id == "t-mini")
        );
    }

    /// The first primary connection keeps the launch's shell of every snapshot file that did not
    /// change, reads a changed or new file, and drops a removed file's shell. Any later
    /// connection reads every file again, so nothing a connection changed outlives it.
    #[gpui_kit::test]
    fn the_first_connection_reads_only_the_linked_snapshots_that_changed(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::ui_tests::mount_app;

        let dir = tempfile::tempdir().expect("config directory");
        let store = LinkedStore::at(dir.path());
        let save = |environment_id: &str, label: &str| {
            let mut shells = LinkedShells::default();
            shells.ensure(environment_id, label);
            shells.restore(environment_id, shell_with_a_thread());
            let snapshot = shells.snapshot(environment_id).expect("a shell");
            store
                .save_shell(environment_id, &snapshot.to_json().expect("serializes"))
                .expect("saved");
        };
        save("kept", "kept");
        save("changed", "changed v1");
        save("removed", "removed");
        let (_, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                assert!(app.connection.is_none());
                app.linked.store = Some(store.clone());
                app.linked.list_saved_shells();
                assert_eq!(app.linked.load_stats.count, 3);
                // A mark only the launch's read holds: a file read again would lose it.
                app.linked
                    .shells
                    .ensure("kept", "kept as the launch read it");

                // While the guest waited, the outgoing app saved, removed and added files.
                save("changed", "changed v2");
                assert!(store.remove_shell("removed"));
                save("later", "later");

                let reload = app.reset_linked_environments();
                assert_eq!(
                    (reload.full, reload.kept, reload.read, reload.dropped),
                    (false, 1, 2, 1),
                    "only the changed and the new file are read"
                );
                let shells = &app.linked.shells;
                assert_eq!(
                    shells.label("kept"),
                    Some("kept as the launch read it"),
                    "an unchanged file is not read again"
                );
                assert_eq!(shells.label("changed"), Some("changed v2"));
                assert!(
                    shells.shell("removed").is_none(),
                    "a removed file's shell goes"
                );
                assert!(
                    shells
                        .shell("later")
                        .is_some_and(|s| s.find_thread("t-mini").is_some())
                );
                // Every environment lists `t-mini`: the first in merge order owns it. Only the
                // earlier file changed, and it keeps its place ahead of the unchanged one.
                let order = |shells: &LinkedShells| {
                    shells
                        .environments()
                        .into_iter()
                        .map(|environment| environment.id)
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    order(shells),
                    ["changed", "kept", "later"],
                    "file-name order"
                );
                let owner = |shells: &LinkedShells| {
                    shells
                        .merged("nick", "nick", &ShellState::default())
                        .origins
                        .environment_of_thread("t-mini")
                        .to_owned()
                };
                assert_eq!(owner(shells), "changed");

                // What a connection changes goes with it.
                app.linked.shells.restore("kept", ShellState::default());
                let reload = app.reset_linked_environments();
                assert!(reload.full, "a later connection reads every file");
                assert_eq!(reload.read, 3);
                let listed = app.linked.shells.shell("kept").expect("listed again");
                assert!(listed.find_thread("t-mini").is_some());
                assert_eq!(app.linked.shells.label("kept"), Some("kept"));
                assert_eq!(
                    order(&app.linked.shells),
                    ["changed", "kept", "later"],
                    "the order reading every file gives"
                );
                assert_eq!(owner(&app.linked.shells), "changed");
            });
        });
    }

    /// The General project a server named last through a switch of the primary connection, which
    /// reads the saved shells again and forgets the configs: from the file, and newer than it.
    #[gpui_kit::test]
    fn a_reset_keeps_which_linked_project_is_general(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().expect("config directory");
        let store = LinkedStore::at(dir.path());
        let save = |shells: &LinkedShells| {
            let snapshot = shells.snapshot("mini").expect("a shell");
            store
                .save_shell("mini", &snapshot.to_json().expect("serializes"))
                .expect("saved");
        };
        let mut running = LinkedShells::default();
        running.ensure("mini", "mini");
        running.restore("mini", shell_with_a_thread());
        running.set_scratch_project("mini", "general-1");
        save(&running);
        let (_, app) = crate::ui_tests::mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.linked.store = Some(store.clone());
                app.reset_linked_environments();
                assert!(app.linked.configs.is_empty());
                let general =
                    |app: &ConnMacApp, id: &str| app.is_linked_scratch_project("mini", id, None);
                assert!(general(app, "general-1"), "as the file says");

                app.record_linked_scratch("general-2".to_owned(), "mini".to_owned());
                app.reset_linked_environments();
                assert!(general(app, "general-2"), "not written yet");
                assert!(!general(app, "general-1"));
                assert!(app.linked.dirty.contains("mini"), "still to be written");
            });
        });
    }

    /// Two writes of one environment land in order: an older one that ran late cannot replace
    /// the newer snapshot.
    #[test]
    fn an_older_linked_snapshot_never_replaces_a_newer_one() {
        let dir = tempfile::tempdir().expect("config directory");
        let store = LinkedStore::at(dir.path());
        let snapshot = |label: &str, serial| {
            let mut running = LinkedShells::default();
            running.ensure("ordered", label);
            running.restore("ordered", shell_with_a_thread());
            ShellWrite {
                serial,
                snapshot: running.snapshot("ordered").expect("a shell"),
            }
        };
        write_linked_shells(&store, vec![snapshot("newer", 1_000_002)]);
        write_linked_shells(&store, vec![snapshot("older", 1_000_001)]);
        let saved = LinkedShellSnapshot::from_json(&store.load_shells()[0]).expect("a snapshot");
        assert_eq!(saved.label, "newer");
    }
}
