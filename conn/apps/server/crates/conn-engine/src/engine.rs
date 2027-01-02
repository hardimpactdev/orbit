//! [`SqliteEngine`]: the [`Engine`] on top of the SQLite store.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use conn_contract::{
    Command, DispatchCommandError, DispatchCommandResult, GetShellSnapshotError,
    GetThreadProjectionError, ShellStreamItem, SubscribeShellInput, SubscribeThreadInput, ThreadId,
    ThreadStreamItem, from_json, to_json,
};
use conn_provider::Provider;
use conn_vcs::setup::MissingBase;
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::commands::{self, CommandError, Effect};
use crate::runner::LiveThread;
use crate::store::{
    ReadPool, Receipt, ReceiptKey, ReceiptOwner, Store, StoreRead, StoreResult, StoredOwner, Tx,
};
use crate::{BoxFuture, Engine, EngineError, EngineHost, Subscription, streams};

/// A folder the engine offers as a project at start. Clients add more at runtime.
#[derive(Clone, Debug)]
pub struct ProjectConfig {
    pub title: String,
    pub workspace_root: String,
}

/// Upstream's `DEFAULT_IDLE_TIMEOUT_MS`.
pub const DEFAULT_IDLE_SESSION: Duration = Duration::from_secs(2 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdleTimeout {
    #[default]
    ProviderDefault,
    After(Duration),
    Disabled,
}

impl IdleTimeout {
    pub(crate) fn duration(self, native_resume: bool) -> Option<Duration> {
        match self {
            Self::ProviderDefault if native_resume => Some(DEFAULT_IDLE_SESSION),
            Self::ProviderDefault => Some(Duration::from_secs(30 * 60)),
            Self::After(duration) => Some(duration),
            Self::Disabled => None,
        }
    }
}

pub struct EngineConfig {
    /// The SQLite file. Created when missing.
    pub database: PathBuf,
    /// Where managed folders live: `scratch/` (No project) and `projects/` (`projects.createNew`).
    /// Defaults to the database's folder.
    pub home: Option<PathBuf>,
    /// The No project's folder. Default `<home>/scratch`. At open the No project moves here,
    /// unless another project has this folder: then open fails. Its existing threads keep the
    /// folder they ran in (`place_scratch`).
    pub scratch: Option<PathBuf>,
    pub projects: Vec<ProjectConfig>,
    /// Folders that are links to the folder of a project, as `(link, folder)`. At open, before
    /// `projects` are added, the project of a link moves to the folder with its settings and
    /// threads (`projects::move_project`). The caller has checked that both are one directory.
    pub linked_roots: Vec<(String, String)>,
    pub providers: Vec<Arc<dyn Provider>>,
    /// The server's shared, changing list of instances. When set, it replaces `providers`.
    pub provider_set: Option<conn_provider::ProviderSet>,
    /// A provider session with no turn for this long is closed, ending its process (a
    /// `claude` child holds about 140 MiB). By default a native-resumable session closes after two minutes, others after thirty.
    pub idle_session: IdleTimeout,
    /// How long background work (a background subagent) may keep an idle session open past
    /// `idle_session`. Default 4 hours, as upstream.
    pub idle_max_hold: Duration,
    /// How long shutdown lets an admitted launch commit or clean up after it cancels the
    /// launch's preparation. A launch still running then is left; the next start removes the
    /// worktree it made. Default 10 seconds.
    pub launch_grace: Duration,
    /// The server's services: agent tools, attachments, worktrees, thread close.
    pub host: Option<Arc<dyn crate::EngineHost>>,
    /// Generates thread titles. Without one, a new thread keeps the title the client sent.
    pub title_generator: Option<Arc<dyn crate::TitleGenerator>>,
    /// Sees every turn start and end. None by default.
    pub turn_observer: Option<Arc<dyn crate::TurnObserver>>,
    /// Captures a git checkpoint of the thread's workspace at each turn, as the upstream server
    /// does (`checkpoint.rs`). Off by default; the server turns it on.
    pub checkpoints: bool,
    /// Lets a new thread start bound to an existing folder (`existing_folder` launches and
    /// batch children of a bound thread, Phase 2G-3). On by default since activation (2G-8);
    /// set it to `false` to refuse new bindings. Saved bindings resolve either way.
    pub folder_launch: bool,
    /// Optional policy overrides for every turn. The server leaves these unset.
    pub runtime_policy_override: Option<RuntimePolicyOverride>,
    /// Observes each live command output chunk as `(turn item id, chunk)` during tests.
    pub command_output_tap: Option<CommandOutputTap>,
    /// Credentials of the server that its agents' processes inherit. No provider event that
    /// holds one is streamed or stored with it ([`conn_provider::EventRedactor`]).
    pub inherited_credentials: Vec<String>,
    /// Stored timestamps and idle release use the system clock unless a test supplies a
    /// [`crate::ManualClock`].
    pub clock: Arc<dyn crate::Clock>,
    /// The zone a command time without one is read in, as V8 reads the host's zone once at
    /// start. Default: the system's.
    pub zone: jiff::tz::TimeZone,
    /// Recover the runs and rollbacks a previous process left active (`restart.rs`), as the
    /// Upstream server does at start. Default on. Off for an inert rehearsal copy
    /// (`CONN_SERVER_INERT`): its runs stay as imported, so nothing continues or touches a
    /// workspace the original still owns. The server holds the effects they replay until
    /// `/mcp` listens ([`Self::hold_effects`]).
    pub recover_runs: bool,
    /// Effects wait in the outbox until [`SqliteEngine::start_effects`]: a server whose host
    /// services start after the engine sets it, so an effect a restart replays finds them
    /// ready (upstream starts its worker once its layers are built).
    pub hold_effects: bool,
    /// `continueThreadsAfterServerUpdate`, resolved per project by the server.
    pub restart_policy: crate::RestartPolicy,
    /// Test hook: [`SqliteEngine::open`] stops before it takes the store's lease.
    #[cfg(test)]
    pub(crate) open_pause: Option<OpenPause>,
}

/// Test hook: `open` sends on `paused` and waits on `release` before its lease, then sends on
/// `finished` when it returns, whatever it returns.
#[cfg(test)]
pub(crate) struct OpenPause {
    pub(crate) paused: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
    pub(crate) finished: std::sync::mpsc::Sender<()>,
}

/// See [`EngineConfig::command_output_tap`].
pub type CommandOutputTap = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// `RuntimePolicyV2Override` in upstream's `RuntimePolicy.ts`: fields that replace the policy the
/// engine derives from the thread.
#[derive(Clone, Debug, Default)]
pub struct RuntimePolicyOverride {
    pub cwd: Option<String>,
    pub approval_policy: Option<Value>,
    pub sandbox_policy: Option<Value>,
}

impl RuntimePolicyOverride {
    pub(crate) fn apply(&self, policy: &mut conn_provider::RuntimePolicy) {
        if let Some(cwd) = &self.cwd {
            policy.cwd = Some(cwd.clone());
        }
        if let Some(approval) = &self.approval_policy {
            policy.approval_policy = Some(approval.clone());
        }
        if let Some(sandbox) = &self.sandbox_policy {
            policy.sandbox_policy = Some(sandbox.clone());
        }
    }
}

impl std::fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineConfig")
            .field("database", &self.database)
            .field("home", &self.home)
            .field("projects", &self.projects)
            .field("providers", &self.providers.len())
            .field("idle_session", &self.idle_session)
            .field("idle_max_hold", &self.idle_max_hold)
            .finish_non_exhaustive()
    }
}

impl EngineConfig {
    pub fn new(database: impl Into<PathBuf>) -> Self {
        Self {
            database: database.into(),
            home: None,
            scratch: None,
            projects: vec![],
            linked_roots: vec![],
            providers: vec![],
            provider_set: None,
            idle_session: IdleTimeout::ProviderDefault,
            idle_max_hold: Duration::from_secs(4 * 60 * 60),
            launch_grace: Duration::from_secs(10),
            host: None,
            title_generator: None,
            turn_observer: None,
            checkpoints: false,
            folder_launch: true,
            runtime_policy_override: None,
            command_output_tap: None,
            inherited_credentials: Vec::new(),
            clock: Arc::new(crate::SystemClock),
            zone: jiff::tz::TimeZone::system(),
            recover_runs: true,
            hold_effects: false,
            restart_policy: crate::RestartPolicy::default(),
            #[cfg(test)]
            open_pause: None,
        }
    }
}

pub struct SqliteEngine {
    pub(crate) inner: Arc<Inner>,
    /// The store's lock ([`lock_store`]): one engine per store. The engine holds it while it
    /// lives, and a task that changes the workspace holds it too ([`Inner::store_lock`]).
    _lock: Arc<std::fs::File>,
}

/// Upstream's `maxAttempts` for an effect, here for the host's cleanup of a closed thread.
const CLOSE_ATTEMPTS: u32 = 5;
/// How long an enable waits for an earlier settle to disable the thread's scheduled tasks: longer
/// than all of the host's tries take.
const DISABLE_WAIT: Duration = Duration::from_secs(10);

/// Why an `existing_worktree` launch is refused: its path is not one of the project's git
/// worktrees.
const UNMANAGED_WORKTREE: &str = "worktreePath must be one of the project's git worktrees.";

/// What a second open of a store that a live engine holds gets.
pub const STORE_IN_USE: &str = "store in use: another engine has this database open";

/// Takes the exclusive advisory lock on `<database>.lock`, as the server's state-directory
/// lock does for its folder. A second engine on the store, in this process or another, gets
/// [`STORE_IN_USE`] before it reads or writes anything. Dropping the file releases it.
fn lock_store(database: &std::path::Path) -> Result<std::fs::File, String> {
    let mut path = resolved(database)
        .map_err(|e| format!("cannot resolve the store {}: {e}", database.display()))?
        .into_os_string();
    path.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("cannot open the store lock {}: {e}", path.display()))?;
    // A child process forked elsewhere in this process holds a copy of the lock's file until
    // its exec closes it, so a lock released a moment ago can still look held: try for a while.
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(STORE_IN_USE.to_owned()),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("cannot lock the store {}: {e}", path.display()));
            }
        }
    }
}

/// The database's real path, so every spelling of one file (a symlink, `..`) shares one lock.
/// A file not created yet resolves through its folder, after any symlink that names it.
fn resolved(database: &std::path::Path) -> std::io::Result<PathBuf> {
    let mut path = database.to_path_buf();
    // A symlink to a file not created yet: follow it by hand, as the kernel's 40-hop limit.
    for _ in 0..40 {
        match std::fs::canonicalize(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => return other,
        }
        let Ok(target) = std::fs::read_link(&path) else {
            let name = path
                .file_name()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
            let parent = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => std::path::Path::new("."),
            };
            return Ok(std::fs::canonicalize(parent)?.join(name));
        };
        path = match path.parent() {
            Some(parent) => parent.join(target),
            None => target,
        };
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

/// How long an open waits for a store lock that looks held.
const LOCK_WAIT: Duration = Duration::from_secs(2);

impl Drop for SqliteEngine {
    /// The engine's owner let go: it never writes again, and the store's lock is free for the
    /// next engine. In the server that happens only as the process ends. Its worker claims
    /// nothing more, and an effect still running (only a test outlives its engine) fails its
    /// next write (`Store::take_ownership`).
    fn drop(&mut self) {
        self.inner.steer_commit_gate.close_for_drop();
        self.inner.shutdown_wake.notify_waiters();
        self.inner.effects_wake.notify_one();
    }
}

/// What worktree cleanup reads in one pass ([`SqliteEngine::cleanup_threads`]): thread shell
/// JSON as clients see it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CleanupThreads {
    /// Live and archived threads, with the fields cleanup reads.
    pub threads: Vec<Value>,
    /// Deleted threads that had a worktree and a branch, with their project's
    /// `workspaceRoot`.
    pub deleted: Vec<Value>,
    /// The live projects (`OrchestrationV2ProjectShell`).
    pub projects: Vec<Value>,
}

impl std::fmt::Debug for SqliteEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteEngine").finish_non_exhaustive()
    }
}

pub(crate) struct Inner {
    store: Arc<Mutex<Store>>,
    /// Pooled read-only WAL connections so slow reads never block live streaming commits.
    readers: Arc<ReadPool>,
    /// The latest committed sequence. Stream tasks wake on it and read from the store. Each
    /// commit sends it (`Tx::commit`).
    pub(crate) notify: Arc<watch::Sender<u64>>,
    /// The sequence of the last commit that wrote a shell change. Shell streams wake on it.
    pub(crate) shell_notify: Arc<watch::Sender<u64>>,
    /// Per-thread wakes: a thread stream wakes only when its own thread commits.
    pub(crate) thread_wakes: Arc<crate::store::ThreadWakes>,
    /// The running voice calls, shared with the store. In memory only.
    pub(crate) voice_calls: Arc<crate::runner::voice_call::VoiceCalls>,
    pub(crate) providers: conn_provider::ProviderSet,
    /// Threads with an open provider session. The only per-thread state kept in memory.
    pub(crate) live: Mutex<HashMap<String, Arc<LiveThread>>>,
    /// Sessions a fresh run moved aside while they still ran background work; the idle
    /// reaper closes each once its work ends or its hold runs out.
    pub(crate) detached: Mutex<Vec<(String, Arc<LiveThread>)>>,
    /// Agent tools of closed sessions whose shared process still runs, by thread, for the
    /// thread's next session on that instance (upstream reuses the credential). Bounded by
    /// [`crate::runner::MAX_KEPT_TOOLS`].
    pub(crate) kept_tools: Mutex<HashMap<String, crate::runner::KeptTools>>,
    pub(crate) home: PathBuf,
    /// [`EngineConfig::scratch`], resolved.
    pub(crate) scratch: PathBuf,
    pub(crate) titles: Option<Arc<dyn crate::TitleGenerator>>,
    pub(crate) observer: Option<Arc<dyn crate::TurnObserver>>,
    pub(crate) host: Option<Arc<dyn crate::EngineHost>>,
    pub(crate) idle_max_hold: Duration,
    /// [`EngineConfig::launch_grace`].
    pub(crate) launch_grace: Duration,
    /// Threads whose launch is making a worktree now; shutdown cancels their setup.
    preparing: Mutex<std::collections::HashSet<String>>,
    /// Live output of running commands for `subscribeCommandOutput`; bounded, never stored.
    pub(crate) command_output: crate::output::CommandOutputHub,
    /// Ephemeral live text previews for opt-in `subscribeThread` subscribers; bounded, never stored.
    pub(crate) live_preview: crate::live_preview::LivePreviewHub,
    /// Optional v3 [`crate::ThreadActorHub`] + [`crate::TurnStore`] + [`crate::ColdPackStore`]
    /// attached at server startup for live cold tool-output tiering and `getTurnItem` hydration.
    pub(crate) turn_hub: std::sync::OnceLock<Arc<crate::thread_actor::ThreadActorHub>>,
    /// Number of connected clients holding an active `subscribeShell` stream (drives `WarmPool`).
    pub(crate) connected_clients: std::sync::atomic::AtomicUsize,
    /// At most one idle pre-warmed ACP thread session kept ready while a client is connected.
    pub(crate) warm_thread: Mutex<Option<String>>,
    /// In-flight background pre-warm handles so a turn arriving mid-open adopts the warm session.
    pub(crate) warm_inflight: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Monotonic generation cancelling pending warm-idle shutdown timers when clients reconnect.
    pub(crate) warm_generation: std::sync::atomic::AtomicU64,
    /// Set when shutdown begins (`begin_shutdown` or `shutdown`); no provider session opens after it.
    pub(crate) shutting_down: std::sync::atomic::AtomicBool,
    /// Set once `shutdown()` itself begins closing sessions (not during `begin_shutdown()` drain).
    pub(crate) shutdown_entered: Arc<std::sync::atomic::AtomicBool>,
    /// Serializes steer fallback `tx.commit` against `shutdown()` and `Drop`.
    pub(crate) steer_commit_gate: Arc<crate::runner::SteerFallbackCommitGate>,
    /// Woken when `shutdown()` or `Drop` runs so retry backoffs exit immediately.
    pub(crate) shutdown_wake: Arc<tokio::sync::Notify>,
    /// Git checkpoints per turn (`checkpoint.rs`); `None` when off.
    pub(crate) checkpoints: Option<Arc<crate::checkpoint::Checkpoints>>,
    /// [`EngineConfig::folder_launch`].
    pub(crate) folder_launch: bool,
    /// OS filesystem dirty tracker (`dirty_watch.rs`) so clean repos skip baseline git spawns.
    pub(crate) dirty_watch: crate::dirty_watch::WorkspaceDirtyTracker,
    /// [`EngineConfig::runtime_policy_override`].
    pub(crate) policy_override: Option<RuntimePolicyOverride>,
    /// [`EngineConfig::command_output_tap`].
    pub(crate) output_tap: Option<CommandOutputTap>,
    /// [`EngineConfig::inherited_credentials`].
    pub(crate) inherited_credentials: Vec<String>,
    /// [`EngineConfig::clock`].
    pub(crate) clock: Arc<dyn crate::Clock>,
    /// [`EngineConfig::idle_session`].
    pub(crate) idle_session: IdleTimeout,
    /// Raised when outbox rows may be claimable (`outbox.rs`); the effect worker waits on it.
    pub(crate) effects_wake: Arc<tokio::sync::Notify>,
    /// Notified after each effect that ran, once its row settled ([`Inner::schedules_disabled`]).
    pub(crate) effect_settled: tokio::sync::Notify,
    /// The effect worker started ([`Inner::ensure_effect_worker`]).
    pub(crate) effect_worker: std::sync::atomic::AtomicBool,
    /// [`EngineConfig::hold_effects`], until [`SqliteEngine::start_effects`].
    pub(crate) effects_held: std::sync::atomic::AtomicBool,
    /// The [`SqliteEngine`] was dropped: the worker stops, and the store refuses its writes.
    pub(crate) engine_dropped: Arc<std::sync::atomic::AtomicBool>,
    /// The store's lock while the engine lives. A task that changes the workspace upgrades it
    /// first and holds it until it is done, so a dropped engine's restore keeps the store from
    /// a replacement. A failed upgrade means the engine is gone: the task touches nothing.
    /// Not an `Arc`: session pumps hold `Inner` for as long as their sessions run.
    pub(crate) store_lock: std::sync::Weak<std::fs::File>,
    /// Test hook: pauses one command inside its transaction, before it commits.
    #[cfg(test)]
    pub(crate) commit_pause: Mutex<Option<CommitPause>>,
    /// Test hooks of the effect worker (`effect_worker.rs`).
    #[cfg(test)]
    pub(crate) worker_hooks: Mutex<crate::effect_worker::TestHooks>,
    thread_gates: crate::thread_locks::ThreadLocks,
    /// Held while a voice call opens the thread's session and loads the thread in it. That may
    /// outlast the call, so what uses the session next waits for it
    /// ([`Inner::session_loaded`]).
    pub(crate) voice_loads: crate::thread_locks::ThreadLocks,
    /// Each running launch holds a read guard; shutdown takes the write side, so it waits
    /// (up to `launch_grace`) for admitted launches to commit or remove what they made.
    launches: tokio::sync::RwLock<()>,
    /// Each running `provider-turn.start` effect holds a read guard until its outbox row
    /// settles (or is left unsettled on shutdown); shutdown takes the write side after closing
    /// sessions, so an accepted start finishes recording its acceptance before exit.
    pub(crate) active_turn_starts: Arc<tokio::sync::RwLock<()>>,
    /// Points where a test holds a launch (`SqliteEngine::test_pause_at`).
    #[cfg(test)]
    pub(crate) pauses: Mutex<HashMap<&'static str, Arc<TestPause>>>,
}

/// A launch held at a named point until the test resumes it.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestPause {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) resume: tokio::sync::Notify,
}

/// A delegated child's checkout, made before its command commits.
struct DelegatedWorktree {
    thread_id: String,
    project_root: String,
    worktree: crate::ProvisionedWorktree,
    /// A `worktree` delegate's: its setup card ends at the commit, since the child's run, not
    /// the card, waits for the setup script.
    delegate: bool,
}

/// Test hook: the command with this id stops inside its transaction, before the commit. It
/// sends on `paused`, then waits on `release`.
#[cfg(test)]
pub(crate) struct CommitPause {
    pub(crate) command_id: String,
    pub(crate) paused: std::sync::mpsc::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

/// Stable project id for a folder, so a fresh database gives clients the same ids.
pub(crate) fn project_id(workspace_root: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in workspace_root.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("project:{hash:016x}")
}

impl SqliteEngine {
    /// Opens the store, adds the configured projects, and, with [`EngineConfig::recover_runs`],
    /// recovers every run a previous process left active (see `restart.rs`): a turn the
    /// provider had continues in a new run.
    pub fn open(config: EngineConfig) -> Result<Self, String> {
        Self::open_unless(config, None)
    }

    /// [`Self::open`], unless `abandoned` is set before the store's lease is taken.
    fn open_unless(
        mut config: EngineConfig,
        abandoned: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Self, String> {
        #[cfg(test)]
        let _finished = config.open_pause.take().map(|pause| {
            let _ = pause.paused.send(());
            let _ = pause.release.recv();
            struct Finished(std::sync::mpsc::Sender<()>);
            impl Drop for Finished {
                fn drop(&mut self) {
                    let _ = self.0.send(());
                }
            }
            Finished(pause.finished)
        });
        let home = config.home.clone().unwrap_or_else(|| {
            config
                .database
                .parent()
                .map(PathBuf::from)
                .unwrap_or_default()
        });
        // Before anything reads or migrates the store.
        let lock = Arc::new(lock_store(&config.database)?);
        let mut store = Store::open(&config.database)?;
        // From here every older engine on this database is fenced.
        let engine_dropped = store.take_ownership(abandoned)?;
        store.set_clock(config.clock.clone());
        store.zone = config.zone.clone();
        store.host = config.host.clone();
        store.generates_titles = config.title_generator.is_some();
        let providers = config
            .provider_set
            .take()
            .unwrap_or_else(|| std::mem::take(&mut config.providers).into());
        store.providers = providers.clone();
        let effects_wake = store.effects_wake.clone();
        let scratch = config
            .scratch
            .clone()
            .unwrap_or_else(|| home.join("scratch"));
        let scratch_root = scratch.to_string_lossy().into_owned();
        let mut tx = store.tx()?;
        // Upstream's `reconcileAfterProcessLoss`: what the previous process left unsettled is
        // cancelled when it was process-bound and runs again when it is replay-safe. An inert
        // copy cancels everything. Keeping it in the startup transaction makes outbox
        // cancellation atomic with steer recovery and run recovery.
        let pending_steers = if config.recover_runs {
            crate::restart::pending_watch_steers(tx.sql())?
        } else {
            vec![]
        };
        tx.reconcile_after_process_loss(config.recover_runs)?;
        let (unfinished, pending_rollbacks, orphaned, rosters) = if config.recover_runs {
            (
                tx.unfinished_runs()?,
                tx.unsettled_rollbacks()?,
                tx.threads_with_live_native_subagents()?,
                tx.threads_with_background_rosters()?,
            )
        } else {
            Default::default()
        };
        for (link, folder) in &config.linked_roots {
            crate::projects::move_project(&mut tx, link, folder)?;
        }
        for project in &config.projects {
            // A configured folder that is the scratch folder: a row there (deleted, or the No
            // project) settles it, and `place_scratch` refuses another live one. Without a row
            // it would become a second project on the No project's folder.
            if crate::projects::normalize_workspace_root(&project.workspace_root)
                == crate::projects::normalize_workspace_root(&scratch_root)
            {
                if tx.project_by_root(&project.workspace_root)?.is_none() {
                    return Err(format!(
                        "{} is both a project and the No project folder; choose another scratch folder",
                        project.workspace_root
                    ));
                }
                continue;
            }
            tx.ensure_project(
                &project_id(&project.workspace_root),
                &project.title,
                &project.workspace_root,
            )?;
        }
        crate::projects::place_scratch(
            &mut tx,
            &scratch_root,
            &crate::projects::default_scratch_root(&home),
        )
        .map_err(|f| f.message)?;
        // A rollback a previous process left unsettled keeps its row, ahead of what the
        // restart writes below, so it still runs before the thread's next turn.
        for pending in &pending_rollbacks {
            crate::rollback::recover_pending(
                &mut tx,
                &pending.thread_id,
                &pending.command_id,
                &pending.phase,
                pending.snapshot.as_ref(),
            )?;
        }
        // No provider process survives a restart: open native subagents never report an end.
        for thread_id in &orphaned {
            crate::families::end_orphaned_native_subagents(&mut tx, thread_id, "cancelled", None)?;
        }
        let mut effects = vec![];
        // Upstream holds the prompts queued in a thread the previous process left unfinished, also
        // one whose only unfinished run is queued: the user decides when they go. Before any
        // replayed effect runs, so a replayed capture cannot start one. Only notices with
        // no durable completion are lost with the old process.
        let mut held = std::collections::HashSet::new();
        for thread_id in unfinished
            .iter()
            .map(|(id, _)| id)
            .chain(pending_steers.iter().map(|steer| &steer.thread_id))
        {
            if held.insert(thread_id.as_str()) {
                commands::cancel_buffered_notifications(&mut tx, thread_id)?;
                crate::pull_requests::reconcile_wakes(&mut tx, thread_id, None)?;
            }
        }
        effects.extend(crate::restart::recover_watch_steers(
            &mut tx,
            &pending_steers,
        )?);
        for thread_id in held {
            commands::hold_queue(&mut tx, thread_id)?;
        }
        // The background tasks on a roster ended with the process: every roster is cleared,
        // and the agent hears which tasks the stopped process left unfinished.
        let previous_start = if config.recover_runs {
            tx.swap_server_start()?
        } else {
            None
        };
        let mut lost = std::collections::BTreeMap::new();
        for thread_id in &rosters {
            let work = crate::restart::lost_background_work(&mut tx, thread_id, previous_start)?;
            lost.insert(thread_id.as_str(), work);
        }
        for (thread_id, run) in unfinished
            .iter()
            .filter(|(_, run)| commands::is_active(run))
        {
            let rosters = lost.remove(thread_id.as_str()).unwrap_or_default();
            let work = crate::restart::LostRoster::fresh_work(&rosters, &run["providerThreadId"]);
            effects.extend(crate::restart::recover(
                &mut tx,
                thread_id,
                run,
                &config.restart_policy,
                work,
            )?);
        }
        // A thread whose turn ended waiting on that work gets a continuation of its own: the
        // latest few, so one start cannot begin a crowd of turns.
        let mut wakes = vec![];
        for (thread_id, rosters) in &lost {
            wakes.extend(crate::restart::settled_wake(
                &tx,
                thread_id,
                rosters,
                &config.restart_policy,
                previous_start,
            )?);
        }
        wakes.sort_by_key(|wake| std::cmp::Reverse(wake.completed_at));
        if wakes.len() > crate::restart::MAX_SETTLED_WAKES {
            eprintln!(
                "conn-engine: {} threads lost background work in the restart; waking the latest {}",
                wakes.len(),
                crate::restart::MAX_SETTLED_WAKES
            );
        }
        for wake in wakes.iter().take(crate::restart::MAX_SETTLED_WAKES) {
            effects.extend(crate::restart::continue_settled(&mut tx, wake)?);
        }
        // `recoverDelegatedTasks`: once recovery decided which runs continue, a delegated
        // child's tasks whose work ended with a cancelled run are published. So are those an
        // orphaned native subagent held: it was just cancelled, though no run is unfinished.
        let recovered: std::collections::BTreeSet<&str> = unfinished
            .iter()
            .map(|(id, _)| id.as_str())
            .chain(orphaned.iter().map(String::as_str))
            .chain(rosters.iter().map(String::as_str))
            .collect();
        for thread_id in recovered {
            effects.extend(crate::families::finalize_tasks(&mut tx, thread_id)?);
        }
        tx.enqueue(None, &effects)?;
        if config.recover_runs {
            crate::orbit_tasks::reconcile_failed_targets(tx.sql(), None)?;
        }
        tx.commit(None)?;
        let readers = Arc::new(ReadPool::open(
            &config.database,
            store.imported_through(),
            config.clock.clone(),
        )?);
        let notify = store.published.clone();
        let shell_notify = store.shell_published.clone();
        let thread_wakes = store.thread_wakes.clone();
        let voice_calls = store.voice_calls.clone();
        let limit_recovery_wake = store.limit_recovery_wake.clone();
        let shutdown_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let steer_commit_gate = Arc::new(crate::runner::SteerFallbackCommitGate::new(
            Arc::clone(&shutdown_entered),
            Arc::clone(&engine_dropped),
            store.interrupt_handle(),
        ));
        let engine = Self {
            inner: Arc::new(Inner {
                store: Arc::new(Mutex::new(store)),
                readers,
                notify,
                shell_notify,
                thread_wakes,
                voice_calls,
                providers,
                live: Mutex::new(HashMap::new()),
                detached: Mutex::new(Vec::new()),
                kept_tools: Mutex::new(HashMap::new()),
                thread_gates: Default::default(),
                voice_loads: Default::default(),
                command_output: crate::output::CommandOutputHub::default(),
                live_preview: crate::live_preview::LivePreviewHub::default(),
                turn_hub: std::sync::OnceLock::new(),
                connected_clients: std::sync::atomic::AtomicUsize::new(0),
                warm_thread: Mutex::new(None),
                warm_inflight: Mutex::new(HashMap::new()),
                warm_generation: std::sync::atomic::AtomicU64::new(0),
                shutting_down: std::sync::atomic::AtomicBool::new(false),
                shutdown_entered,
                steer_commit_gate,
                shutdown_wake: Arc::new(tokio::sync::Notify::new()),
                home,
                scratch,
                titles: config.title_generator.clone(),
                observer: config.turn_observer.clone(),
                host: config.host.clone(),
                idle_max_hold: config.idle_max_hold,
                launch_grace: config.launch_grace,
                preparing: Mutex::new(std::collections::HashSet::new()),
                checkpoints: config
                    .checkpoints
                    .then(Arc::<crate::checkpoint::Checkpoints>::default),
                folder_launch: config.folder_launch,
                dirty_watch: crate::dirty_watch::WorkspaceDirtyTracker::default(),
                policy_override: config.runtime_policy_override.clone(),
                output_tap: config.command_output_tap.clone(),
                inherited_credentials: config.inherited_credentials.clone(),
                clock: config.clock.clone(),
                idle_session: config.idle_session,
                effects_wake,
                effect_settled: tokio::sync::Notify::new(),
                effect_worker: std::sync::atomic::AtomicBool::new(false),
                effects_held: std::sync::atomic::AtomicBool::new(config.hold_effects),
                engine_dropped,
                store_lock: Arc::downgrade(&lock),
                #[cfg(test)]
                commit_pause: Mutex::new(None),
                #[cfg(test)]
                worker_hooks: Mutex::default(),
                launches: tokio::sync::RwLock::new(()),
                active_turn_starts: Arc::new(tokio::sync::RwLock::new(())),
                #[cfg(test)]
                pauses: Mutex::new(HashMap::new()),
            }),
            _lock: lock,
        };
        // The reaper starts on the caller's runtime; `open` never blocks.
        if tokio::runtime::Handle::try_current().is_ok()
            && let Some(minimum) = config.idle_session.duration(true)
        {
            let inner = Arc::downgrade(&engine.inner);
            let idle = config.idle_session;
            tokio::spawn(async move {
                let every = (minimum / 2).max(Duration::from_millis(10));
                loop {
                    tokio::time::sleep(every).await;
                    // The engine is gone: stop.
                    let Some(inner) = inner.upgrade() else { return };
                    inner.reap_idle(idle).await;
                }
            });
        }
        engine.inner.ensure_effect_worker();
        crate::limit_recovery::start(&engine.inner, limit_recovery_wake);
        Ok(engine)
    }

    /// [`Self::open`] for a caller on the runtime: the store is opened, migrated and recovered
    /// on the blocking pool (AGENTS rule 2), and the effect worker starts once recovery
    /// committed.
    ///
    /// The open goes on when the caller drops this future; it then takes no lease, so an engine
    /// opened after the drop keeps the store.
    pub async fn start(config: EngineConfig) -> Result<Self, String> {
        struct AbandonOnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for AbandonOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _guard = AbandonOnDrop(abandoned.clone());
        tokio::task::spawn_blocking(move || Self::open_unless(config, Some(&abandoned)))
            .await
            .map_err(|e| format!("the engine's open stopped: {e}"))?
    }

    /// Puts a completed run back to `waiting` with no checkpoint, as a kill between the
    /// provider's end and the capture leaves it.
    /// Attaches the v3 [`crate::thread_actor::ThreadActorHub`] and its [`crate::turn_store::TurnStore`]
    /// and [`crate::cold_pack::ColdPackStore`] so live tool outputs tier into daily cold packs and
    /// `orchestration.getTurnItem` hydrates them transparently.
    pub fn attach_turn_hub(&self, hub: Arc<crate::thread_actor::ThreadActorHub>) {
        let _ = self.inner.turn_hub.set(hub);
    }

    /// Returns the attached v3 [`crate::thread_actor::ThreadActorHub`], if configured.
    #[must_use]
    pub fn turn_hub(&self) -> Option<&Arc<crate::thread_actor::ThreadActorHub>> {
        self.inner.turn_hub.get()
    }

    /// The scheduled sweep of `engine.sqlite` (`maintenance.rs`), one bounded write at a time:
    /// superseded events, also those an earlier pass left behind; the history rows of settled
    /// threads quiet for longer than `retention_days`, keeping their records and cleanup
    /// evidence; receipts older than that; then the free pages and B-tree slack this leaves,
    /// rewriting the file only when it is small and no run is open.
    pub async fn maintenance_sweep(
        &self,
        retention_days: u64,
    ) -> Result<crate::MaintenanceReport, String> {
        crate::maintenance::sweep(&self.inner, retention_days).await
    }

    /// Holds a workspace's checkpoint lock, so a capture or a rollback there waits.
    #[cfg(test)]
    pub(crate) async fn test_hold_workspace(
        &self,
        cwd: &str,
    ) -> conn_vcs::locks::WorkspaceLock<'_> {
        self.inner
            .checkpoints
            .as_ref()
            .expect("checkpoints on")
            .workspace(cwd)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn test_force_waiting(&self, thread_id: &str, run_id: &str) {
        let (tid, rid) = (thread_id.to_owned(), run_id.to_owned());
        self.inner
            .write(move |tx| {
                if let Some(mut run) = tx.entity(&tid, "runs", &rid)? {
                    run["status"] = serde_json::json!("waiting");
                    run["completedAt"] = Value::Null;
                    run["checkpointId"] = Value::Null;
                    tx.append(crate::store::Draft::new(&tid, "run.updated", run).run(Some(&rid)))?;
                }
                Ok(())
            })
            .await
            .expect("force waiting");
    }

    /// Holds `thread_id`'s effect lane with a running row, as an effect that has not ended.
    /// Returns the row for [`Self::test_release_lane`].
    #[cfg(test)]
    pub(crate) async fn test_hold_lane(&self, thread_id: &str) -> i64 {
        let tid = thread_id.to_owned();
        self.inner
            .db(move |store| {
                store
                    .raw()
                    .execute(
                        "INSERT INTO effect_outbox (thread_id, lane, effect_type, payload, status,
                           created_at, updated_at)
                         VALUES (?1, 'thread', 'test.hold', '{}', 'running', '', '')",
                        [&tid],
                    )
                    .expect("hold lane");
                store.raw().last_insert_rowid()
            })
            .await
    }

    /// Ends a hold from [`Self::test_hold_lane`]: the thread's next effect may run.
    #[cfg(test)]
    pub(crate) async fn test_release_lane(&self, id: i64) {
        self.inner
            .db(move |store| store.settle_effect(id, crate::outbox::Settled::Succeeded, None))
            .await
            .expect("release lane");
        self.inner.effects_wake.notify_one();
    }

    /// Every stored event of a thread as `(type, payload)`, oldest first.
    #[cfg(test)]
    pub(crate) async fn test_events(&self, thread_id: &str) -> Vec<(String, Value)> {
        let tid = thread_id.to_owned();
        self.inner
            .db(move |store| store.thread_events_after(&tid, 0, 100_000))
            .await
            .expect("events")
            .into_iter()
            .map(|(_, e)| {
                (
                    e["type"].as_str().unwrap_or_default().to_owned(),
                    e["payload"].clone(),
                )
            })
            .collect()
    }

    /// Starts the effect worker of an engine opened with [`EngineConfig::hold_effects`], on the
    /// caller's runtime.
    pub fn start_effects(&self) {
        self.inner
            .effects_held
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.inner.ensure_effect_worker();
    }

    /// Every live thread's stored worktree path, `(thread id, path)`, with the live projects:
    /// what worktree cleanup reads again before a removal, without parsing every shell.
    pub async fn worktree_bindings(&self) -> Result<(Vec<(String, String)>, Vec<Value>), String> {
        self.inner
            .read(|store| Ok((store.worktree_bindings()?, store.projects_snapshot()?)))
            .await
    }

    /// Every stored thread's folder binding, deleted threads included, as `(thread id,
    /// folderPath)`: worktree cleanup keeps a checkout that holds any of them.
    pub async fn folder_bindings(&self) -> Result<Vec<(String, Value)>, String> {
        self.inner.read(|store| store.folder_bindings()).await
    }

    /// The shells of `ids`, as [`CleanupThreads::threads`] holds them.
    pub async fn cleanup_shells(&self, ids: Vec<String>) -> Result<Vec<Value>, String> {
        self.inner
            .read(move |store| store.cleanup_shells(&ids))
            .await
    }

    /// The threads worktree cleanup weighs, with the live projects (see [`CleanupThreads`]).
    pub async fn cleanup_threads(&self) -> Result<CleanupThreads, String> {
        self.inner
            .read(|store| {
                let (threads, deleted) = store.cleanup_threads()?;
                let projects = store.projects_snapshot()?;
                Ok(CleanupThreads {
                    threads,
                    deleted,
                    projects,
                })
            })
            .await
    }

    /// The folders open provider sessions work in. A session can outlive its run, so a
    /// worktree it works in is still in use (`ProviderSessionManager.isLive`).
    pub async fn open_session_cwds(&self) -> Result<Vec<String>, String> {
        let threads: Vec<String> = crate::lock(&self.inner.live).keys().cloned().collect();
        // A session a fresh run moved aside still runs in its folder (upstream checks each provider
        // session, `storageCleanup.ts`). Its folder comes from memory: archiving deletes the
        // thread's session rows and closes only the current session.
        let detached: Vec<String> = crate::lock(&self.inner.detached)
            .iter()
            .filter_map(|(_, live)| live.cwd.clone())
            .collect();
        if threads.is_empty() {
            return Ok(detached);
        }
        self.inner
            .read(move |store| {
                let mut cwds = detached;
                for thread in threads {
                    let sessions = store.entities(&thread, "providerSessions")?;
                    cwds.extend(sessions.into_iter().filter_map(|session| {
                        (session["status"] != "stopped")
                            .then(|| session["cwd"].as_str().map(str::to_owned))
                            .flatten()
                    }));
                }
                Ok(cwds)
            })
            .await
    }

    /// The per-checkout lease (upstream's `withWorkspaceLease`): turn starts, checkpoint captures and
    /// rollbacks take it, and so do terminal starts and worktree removal. `None` when
    /// checkpoints are off.
    pub fn workspace_locks(&self) -> Option<Arc<conn_vcs::locks::WorkspaceLocks>> {
        self.inner.checkpoints.clone()
    }

    /// Now, by the engine's clock, in milliseconds since the epoch.
    pub fn now_millis(&self) -> u64 {
        self.inner.clock.now_millis()
    }

    /// The project id the engine gives a configured folder.
    /// The threads automatic settlement may consider now, as shell rows with the fields its
    /// decision reads (`getSettlementCandidates`); with `thread_id`, at most that thread.
    pub async fn settlement_candidates(
        &self,
        thread_id: Option<String>,
    ) -> Result<Vec<Value>, String> {
        self.inner
            .read(move |store| store.settlement_candidates(thread_id.as_deref()))
            .await
    }

    /// A live thread's stored record, without its history.
    pub async fn thread_record(&self, thread_id: String) -> Result<Option<Value>, String> {
        self.inner
            .read(move |store| store.thread_record(&thread_id))
            .await
    }

    /// Only the records idle compaction decides on, shaped as a thread projection.
    pub async fn idle_compaction_records(
        &self,
        thread_id: String,
    ) -> Result<Option<Value>, String> {
        self.inner
            .read(move |store| store.idle_compaction_records(&thread_id))
            .await
    }

    /// A live thread's shell row, as the shell stream last sent it.
    pub async fn thread_shell(&self, thread_id: String) -> Result<Option<Value>, String> {
        self.inner
            .read(move |store| store.stored_shell(&thread_id))
            .await
    }

    pub fn project_id_for(workspace_root: &str) -> String {
        project_id(workspace_root)
    }

    /// Closes the provider sessions that are idle now, by the engine's clock. The server's
    /// reaper does this on its own every half `idle_session`; a replay on a
    /// [`crate::ManualClock`] calls it after it moves the clock, as upstream's `TestClock.adjust`
    /// wakes upstream's idle release.
    pub async fn release_idle_sessions(&self) {
        self.inner.reap_idle(self.inner.idle_session).await;
    }

    /// One page of the whole event log after `after`, oldest first, as
    /// `OrchestrationV2StoredEvent` rows. Clients read the streams.
    pub async fn stored_events(&self, after: u64, limit: usize) -> Result<Vec<Value>, String> {
        self.inner
            .read(move |store| store.stored_events_after(after, limit))
            .await
    }

    /// Whether the provider accepted the run's turn start (`Session::start_turn` returned).
    pub async fn run_start_accepted(&self, run_id: &str) -> bool {
        let run_id = run_id.to_owned();
        self.inner
            .db(move |store| -> Result<bool, String> {
                let tx = store.tx()?;
                let accepted = tx.start_accepted(&run_id);
                tx.rollback();
                Ok(accepted)
            })
            .await
            .unwrap_or(false)
    }
}

/// A failed launch, with a machine-readable cause for selection and folder refusals.
struct LaunchFailure {
    message: String,
    internal: bool,
    cause: Option<Value>,
}

impl From<(String, bool)> for LaunchFailure {
    fn from((message, internal): (String, bool)) -> Self {
        Self {
            message,
            internal,
            cause: None,
        }
    }
}

impl From<commands::SelectionRefusal> for LaunchFailure {
    fn from(refusal: commands::SelectionRefusal) -> Self {
        Self {
            message: refusal.message,
            internal: false,
            cause: Some(selection_refused_cause(refusal.kind)),
        }
    }
}

pub(crate) enum DispatchError {
    Rejected(String),
    /// [`CommandError::ThreadArchived`]: the public dispatch names upstream's error as the cause.
    ThreadArchived(String),
    /// [`CommandError::SelectionRefused`]: the public dispatch names its kind in the cause.
    SelectionRefused(commands::SelectionRefusal),
    /// [`CommandError::InVoiceCall`]: the public dispatch names it in the cause, as retryable.
    InVoiceCall(String),
    /// Transient SQLite `BUSY`/`LOCKED` contention; retryable by callers such as steer fallback.
    StoreBusy(String),
    Internal(String),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Rejected(message)
        | Self::ThreadArchived(message)
        | Self::InVoiceCall(message)
        | Self::SelectionRefused(commands::SelectionRefusal { message, .. })
        | Self::StoreBusy(message)
        | Self::Internal(message)) = self;
        f.write_str(message)
    }
}

impl Inner {
    pub(crate) async fn lock_thread(&self, thread_id: &str) -> crate::thread_locks::Guard<'_> {
        self.thread_gates.lock(thread_id).await
    }

    /// Runs `f` on the writer connection and classifies a failed `StoreResult` as
    /// [`DispatchError::StoreBusy`] when SQLite reported `BUSY` or `LOCKED`.
    pub(crate) async fn db_store<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T, String> + Send + 'static,
    ) -> Result<T, DispatchError> {
        let (result, locked) = self
            .db(move |store| crate::store::capture_sqlite_lock(|| f(store)))
            .await;
        result.map_err(|message| {
            if locked {
                DispatchError::StoreBusy(message)
            } else {
                DispatchError::Internal(message)
            }
        })
    }

    /// Runs `f` on a pooled read-only WAL connection and classifies transient `BUSY`/`LOCKED`
    /// errors as [`DispatchError::StoreBusy`].
    async fn read_store<T: Send + 'static>(
        &self,
        f: impl FnOnce(&StoreRead<'_>) -> Result<T, String> + Send + 'static,
    ) -> Result<T, DispatchError> {
        let pool = self.readers.clone();
        let permit = pool.acquire_permit().await;
        let (result, locked) = tokio::task::spawn_blocking(move || {
            crate::store::capture_sqlite_lock(|| pool.run_with_permit(permit, f))
        })
        .await
        .expect("store read task panicked");
        result.map_err(|message| {
            if locked {
                DispatchError::StoreBusy(message)
            } else {
                DispatchError::Internal(message)
            }
        })
    }

    /// Runs `f` on the blocking pool against the single writer connection, so SQLite never
    /// stalls the event loop.
    pub(crate) async fn db<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> T + Send + 'static,
    ) -> T {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = crate::lock(&store);
            f(&mut guard)
        })
        .await
        .expect("store task panicked")
    }

    /// Runs `f` on a pooled read-only WAL connection so slow reads never block live commits.
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&StoreRead<'_>) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        let pool = self.readers.clone();
        let permit = pool.acquire_permit().await;
        tokio::task::spawn_blocking(move || pool.run_with_permit(permit, f))
            .await
            .expect("store read task panicked")
    }

    /// One atomic write. Its commit wakes the streams.
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Tx<'_>) -> StoreResult<T> + Send + 'static,
    ) -> StoreResult<T> {
        self.db(move |store| {
            let mut tx = store.tx()?;
            match f(&mut tx) {
                Ok(value) => tx.commit(None).map(|_| value),
                Err(e) => {
                    tx.rollback();
                    Err(e)
                }
            }
        })
        .await
    }

    /// Decides, commits and starts the effects of one command. Returns the sequence to wait
    /// for and whether the command had already been accepted (a retry).
    pub(crate) async fn dispatch_value(
        self: &Arc<Self>,
        command: Value,
    ) -> Result<(u64, bool), DispatchError> {
        self.dispatch_value_guarded(command, None, None).await
    }

    /// Freeze fresh choices before transition planning, delegation, and the
    /// ownership guard. Receipt replay must not depend on today's catalog.
    async fn pin_command(&self, command: &mut Value) -> Result<(), DispatchError> {
        use conn_provider::manifest::{is_family, pin_selection};
        let first = &command["initialMessage"]["modelSelection"];
        if !commands::names_selection(command)
            || !(command["modelSelection"]["model"].is_string() || first["model"].is_string())
        {
            return Ok(());
        }
        let listing = self.provider_listing();
        if !(is_family(&listing, &command["modelSelection"]) || is_family(&listing, first)) {
            return Ok(());
        }
        let id = command["commandId"].as_str().unwrap_or_default().to_owned();
        let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
        let needs_instance = command["type"] == "message.dispatch"
            && !command["modelSelection"]["instanceId"].is_string()
            && !command["modelSelection"]["provider"].is_string();
        let (accepted, instance) = self
            .db_store(move |store| {
                if store.receipt(&id)?.is_some() {
                    return Ok((true, None));
                }
                let instance = if needs_instance {
                    store
                        .reader()
                        .thread(&thread_id)?
                        .map(|t| t["modelSelection"]["instanceId"].clone())
                } else {
                    None
                };
                Ok((false, instance))
            })
            .await?;
        if accepted {
            return Ok(());
        }
        if let Some(instance) = instance {
            command["modelSelection"]["instanceId"] = instance;
        }
        let pin = |selection: &mut Value| {
            pin_selection(&listing, selection).map_err(|why| {
                DispatchError::SelectionRefused(commands::SelectionRefusal::new(
                    commands::SelectionRefusalKind::Model,
                    why,
                ))
            })
        };
        pin(&mut command["modelSelection"])?;
        if is_family(&listing, &command["initialMessage"]["modelSelection"]) {
            let instance = command["modelSelection"]["instanceId"].clone();
            let first = &mut command["initialMessage"]["modelSelection"];
            if first["instanceId"].is_null() && first["provider"].is_null() {
                first["instanceId"] = instance;
            }
            pin(first)?;
        }
        Ok(())
    }

    /// [`Self::dispatch_value`] with an ownership check that runs in the command's own
    /// transaction (`guard.rs`).
    pub(crate) async fn dispatch_value_guarded(
        self: &Arc<Self>,
        command: Value,
        guard: Option<crate::guard::DispatchGuard>,
        commit_gate: Option<Arc<dyn crate::guard::CommitGate>>,
    ) -> Result<(u64, bool), DispatchError> {
        if let Some(host) = &self.host {
            host.refresh_settings().await;
        }
        let mut command = command;
        self.pin_command(&mut command).await?;
        let (command, claimed) = self.claim_attachments(command).await?;
        let command = self.plan_selection(command).await?;
        let command = self.rollback_capabilities(command).await?;
        let command = self.target_capabilities(command).await?;
        let (command, worktree) = match self.delegated_worktree(command).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if let (Some(claimed), Some(host)) = (claimed, &self.host) {
                    host.release_attachments(claimed).await;
                }
                return Err(error);
            }
        };
        // A paused commit committed nothing: wait for access, then check everything again
        // (ownership included) in a fresh transaction.
        // Only a guarded commit can pause and retry: the ordinary path passes the command by
        // value, with no copy of its body.
        if commit_gate.is_none() {
            let result = self.dispatch_claimed(command, guard, None).await;
            // A refusal or a replay keeps none of this attempt's copies.
            if let (Err(_) | Ok((_, true)), Some(claimed), Some(host)) =
                (&result, claimed, &self.host)
            {
                host.release_attachments(claimed).await;
            }
            self.settle_delegated_worktree(worktree, &result).await;
            return result;
        }
        let result = loop {
            let result = self
                .dispatch_claimed(command.clone(), guard.clone(), commit_gate.clone())
                .await;
            match (&result, &commit_gate) {
                (Err(DispatchError::Rejected(message)), Some(gate))
                    if message == crate::guard::COMMIT_PAUSED =>
                {
                    if !gate.wait_until_open().await {
                        break Err(DispatchError::Rejected(
                            "The caller's access was revoked.".into(),
                        ));
                    }
                }
                _ => break result,
            }
        };
        if let (Err(_) | Ok((_, true)), Some(claimed), Some(host)) = (&result, claimed, &self.host)
        {
            host.release_attachments(claimed).await;
        }
        self.settle_delegated_worktree(worktree, &result).await;
        result
    }

    /// `delegate_task` with isolation `worktree` (`workspaceStrategy: {type: "worktree"}`): the
    /// child's checkout is made before the command commits, as a worktree launch makes its
    /// thread's, and the child thread records its branch and path. Upstream prepares the same
    /// checkout after the command. Either way the checkout runs no setup script: the child's
    /// run waits in `preparing` while `/mcp` runs it (`prepared-run.release`). A command
    /// already accepted makes nothing: its child keeps the first checkout.
    /// A shared child or a fork of a thread bound to its own folder is a new directory-bound
    /// thread (Phase 2G-3): the folder-launch switch must be on and the parent's folder must
    /// still be exactly where its binding says, before the new thread or its run is written. A
    /// retry of an accepted request replays without the check.
    async fn admit_bound_child(&self, command: &Value) -> Result<(), DispatchError> {
        let parent_field = match command["type"].as_str() {
            Some("delegated_task.request")
                if command["workspaceStrategy"]["type"] != "worktree" =>
            {
                "parentThreadId"
            }
            Some("thread.fork") => "sourceThreadId",
            _ => return Ok(()),
        };
        let id = command["commandId"].as_str().unwrap_or_default().to_owned();
        let parent_id = command[parent_field]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let parent = self
            .db_store(move |store| -> Result<Option<Value>, String> {
                if store.receipt(&id)?.is_some() {
                    return Ok(None);
                }
                let tx = store.tx()?;
                let parent = tx.thread(&parent_id);
                tx.rollback();
                Ok(parent?.filter(crate::directory::is_bound))
            })
            .await?;
        let Some(parent) = parent else {
            return Ok(());
        };
        // Its child works in the same folder: a request for another checkout is refused, never
        // ignored.
        if !command["workspaceStrategy"].is_null() {
            return Err(DispatchError::Rejected(
                "A thread bound to its own folder delegates only into that folder. Omit the \
                 workspace strategy."
                    .to_owned(),
            ));
        }
        if !self.folder_launch {
            return Err(DispatchError::Rejected(
                crate::directory::FOLDER_LAUNCH_OFF.to_owned(),
            ));
        }
        // The exact saved path: one that now resolves elsewhere is refused, never followed.
        let folder = crate::directory::resolve(&parent, None)
            .map_err(DispatchError::Rejected)?
            .folder()
            .map(str::to_owned)
            .unwrap_or_default();
        crate::directory::verify_folder_async(folder.clone())
            .await
            .map_err(DispatchError::Rejected)?;
        let project = parent["projectId"].as_str().unwrap_or_default();
        self.refuse_other_owner(project, &folder)
            .await
            .map_err(|e| {
                if e.internal {
                    DispatchError::Internal(e.message)
                } else {
                    DispatchError::Rejected(e.message)
                }
            })
    }

    async fn delegated_worktree(
        &self,
        mut command: Value,
    ) -> Result<(Value, Option<DelegatedWorktree>), DispatchError> {
        self.admit_bound_child(&command).await?;
        if command["type"] != "delegated_task.request"
            || command["workspaceStrategy"]["type"] != "worktree"
        {
            return Ok((command, None));
        }
        let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
        let parent_id = command["parentThreadId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let parent_run_id = command["parentRunId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let id = command_id.clone();
        let (seen, found) = self
            .db_store(move |store| -> Result<(bool, ChildBase), String> {
                let seen = store.receipt(&id)?.is_some();
                let tx = store.tx()?;
                let found = child_checkout(&tx, &parent_id, &parent_run_id);
                tx.rollback();
                Ok((seen, found?))
            })
            .await?;
        if seen {
            return Ok((command, None));
        }
        // Checked again when the command commits.
        commands::check_selection(
            &self.provider_listing(),
            &commands::normalize_model_selection(&command["modelSelection"]),
        )
        .map_err(DispatchError::SelectionRefused)?;
        let found = match found {
            // A thread in its own folder makes no managed checkout for its children.
            ChildBase::BoundFolder => {
                return Err(DispatchError::Rejected(
                    "A thread bound to its own folder cannot delegate into a new worktree.".into(),
                ));
            }
            ChildBase::Managed(checkout) => Some(checkout),
            ChildBase::None => None,
        };
        // The handler's refusals that need no write are checked first, so a command it would
        // refuse makes no checkout: no parent, project or running parent run, or no task.
        // It checks them again when it commits.
        let task_given = command["task"]
            .as_str()
            .is_some_and(|t| !t.trim().is_empty());
        let Some(ChildCheckout {
            project_id,
            root,
            link_origin,
        }) = found.filter(|_| task_given)
        else {
            return Ok((command, None));
        };
        let Some(host) = &self.host else {
            return Err(DispatchError::Rejected(
                "This server cannot create worktrees.".into(),
            ));
        };
        let thread_id = crate::families::child_thread_id(&command_id);
        let strategy = &command["workspaceStrategy"];
        let made = host
            .provision_worktree(crate::WorktreeRequest {
                thread_id: thread_id.clone(),
                project_id: Some(project_id),
                link_origin,
                run_setup: false,
                project_root: root.clone(),
                base_ref: strategy["baseRef"].as_str().unwrap_or("HEAD").to_owned(),
                branch: strategy["branch"].as_str().map(str::to_owned),
                start_from_origin: strategy["startFromOrigin"] == true,
                missing_base: MissingBase::Fail,
            })
            .await
            .map_err(DispatchError::Rejected)?;
        command["branch"] = json!(made.branch);
        command["worktreePath"] = json!(made.path);
        Ok((
            command,
            Some(DelegatedWorktree {
                thread_id,
                project_root: root,
                worktree: made,
                delegate: true,
            }),
        ))
    }

    /// A child worktree whose command was refused, or replayed by a concurrent retry that
    /// committed first, is removed with its branch.
    async fn settle_delegated_worktree(
        &self,
        worktree: Option<DelegatedWorktree>,
        result: &Result<(u64, bool), DispatchError>,
    ) {
        let (Some(made), Some(host)) = (worktree, &self.host) else {
            return;
        };
        let refused = match result {
            Ok((_, false)) => {
                if made.delegate {
                    host.launch_committed(&made.thread_id);
                }
                return;
            }
            Ok((_, true)) => None,
            Err(error) => Some(error.to_string()),
        };
        let (thread_id, path) = (made.thread_id.clone(), made.worktree.path.clone());
        if let Err(error) = host
            .discard_worktree(made.thread_id, made.project_root, made.worktree, refused)
            .await
        {
            eprintln!(
                "conn-engine: the worktree {path} that thread {thread_id} made stays: {error}"
            );
        }
    }

    /// The provider listing the selection admission reads: the host's, else this engine's own
    /// instances' entries, as the server lists them.
    fn provider_listing(&self) -> Vec<Value> {
        if let Some(listing) = self.host.as_ref().and_then(|host| host.provider_listing()) {
            return listing;
        }
        let checked_at = conn_support::time::iso_from_ms(conn_support::time::now_ms());
        self.providers
            .snapshot()
            .iter()
            .filter_map(|provider| provider.server_provider_entry(&checked_at))
            .collect()
    }

    /// `ProviderSwitchService.plan` for a model change on the thread's instance: the provider
    /// classifies it (`planSelectionTransition`) against its live session's capabilities.
    /// Without a session row the change applies at the next turn, as in upstream. The plan travels
    /// with the command to its handler as `selectionTransition`.
    async fn plan_selection(&self, mut command: Value) -> Result<Value, DispatchError> {
        if command["type"] != "thread.model-selection.set" {
            return Ok(command);
        }
        let target = commands::normalize_model_selection(&command["modelSelection"]);
        let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
        let instance = target["instanceId"].as_str().unwrap_or_default().to_owned();
        let tid = thread_id.clone();
        let inst = instance.clone();
        let (current, capabilities) = self
            .db_store(move |store| -> Result<(Value, Option<Value>), String> {
                let tx = store.tx()?;
                let current = tx
                    .thread(&tid)?
                    .map(|t| t["modelSelection"].clone())
                    .unwrap_or(Value::Null);
                let capabilities = tx
                    .entities_where(&tid, "providerSessions", "providerInstanceId", &inst)?
                    .into_iter()
                    .max_by_key(|s| s["updatedAt"].as_str().unwrap_or_default().to_owned())
                    .map(|s| s["capabilities"].clone());
                tx.rollback();
                Ok((current, capabilities))
            })
            .await?;
        let current = commands::normalize_model_selection(&current);
        let same_instance = current["instanceId"] == target["instanceId"];
        let plan = match (same_instance && current != target, capabilities) {
            (true, Some(capabilities)) => {
                let provider = self.providers.get(&instance);
                let decoded = (from_json(current), from_json(target));
                match (provider, decoded) {
                    (Some(provider), (Ok(current), Ok(target))) => provider
                        .plan_selection_transition(&conn_provider::SelectionTransitionInput {
                            current,
                            target,
                            session_capabilities: capabilities,
                        }),
                    _ => conn_provider::SelectionTransitionPlan::ApplyOnNextTurn,
                }
            }
            _ => conn_provider::SelectionTransitionPlan::ApplyOnNextTurn,
        };
        command["selectionTransition"] = match plan {
            conn_provider::SelectionTransitionPlan::ApplyOnNextTurn => {
                json!({"type": "apply_on_next_turn"})
            }
            conn_provider::SelectionTransitionPlan::RestartSession => {
                json!({"type": "restart_session"})
            }
            conn_provider::SelectionTransitionPlan::CreateWithHandoff => {
                json!({"type": "create_with_handoff"})
            }
            conn_provider::SelectionTransitionPlan::Reject { reason } => {
                json!({"type": "reject", "reason": reason})
            }
        };
        Ok(command)
    }

    /// `checkpoint.rollback` asks the thread's provider instance for its capabilities, as upstream's
    /// admission does (`providerAdapters.get(..).getCapabilities()`); the handler checks them
    /// (`providerCapabilities`: the instance and its capabilities, or why there are none).
    async fn rollback_capabilities(&self, mut command: Value) -> Result<Value, DispatchError> {
        if command["type"] != "checkpoint.rollback" {
            return Ok(command);
        }
        let tid = command["threadId"].as_str().unwrap_or_default().to_owned();
        let instance = self
            .db_store(move |store| -> Result<Option<String>, String> {
                let tx = store.tx()?;
                let thread = tx.thread(&tid)?;
                tx.rollback();
                Ok(thread.map(|t| {
                    t["modelSelection"]["instanceId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned()
                }))
            })
            .await?;
        // No thread: the handler refuses the command.
        let Some(instance) = instance else {
            return Ok(command);
        };
        // As a turn start finds it: only a thread that names no instance may use the one
        // configured provider.
        let provider = self.providers.resolve(&instance);
        command["providerCapabilities"] = match provider {
            Some(provider) => match provider.capabilities().await {
                Ok(capabilities) => {
                    json!({"instanceId": instance, "capabilities": to_json(&capabilities)})
                }
                Err(e) => json!({"instanceId": instance, "error": e.to_string()}),
            },
            None => json!({"instanceId": instance,
                "error": format!("No provider instance `{instance}` is configured on this server.")}),
        };
        Ok(command)
    }

    /// A message's run may switch providers; the handler checks that the run's instance takes
    /// the history (`ensureContextHandoff`), as upstream asks `getCapabilities` of the target adapter.
    async fn target_capabilities(&self, mut command: Value) -> Result<Value, DispatchError> {
        if command["type"] != "message.dispatch" {
            return Ok(command);
        }
        let instance = match command["modelSelection"]["instanceId"].as_str() {
            Some(instance) => instance.to_owned(),
            None => {
                let tid = command["threadId"].as_str().unwrap_or_default().to_owned();
                let instance = self
                    .read_store(move |store| {
                        Ok(store.thread(&tid)?.and_then(|t| {
                            t["modelSelection"]["instanceId"]
                                .as_str()
                                .map(str::to_owned)
                        }))
                    })
                    .await?;
                // No thread: the handler refuses the command.
                let Some(instance) = instance else {
                    return Ok(command);
                };
                instance
            }
        };
        // An instance this server does not serve fails at the turn start, as before.
        if let Some(provider) = self.providers.resolve(&instance)
            && let Ok(capabilities) = provider.capabilities().await
        {
            command["targetCapabilities"] = to_json(&capabilities);
        }
        Ok(command)
    }

    /// A message's pending uploads become the thread's files before the command is written
    /// (`ThreadMessageIntake`): a new message, a queued message's edit, and the files each
    /// answer to a question carries. A retried command keeps what it claimed first: the
    /// receipt is read before any file. Returns the command and the copies it made, which a
    /// refused command releases.
    async fn claim_attachments(
        &self,
        mut command: Value,
    ) -> Result<(Value, Option<Value>), DispatchError> {
        let Some(host) = &self.host else {
            return Ok((command, None));
        };
        let kind = command["type"].as_str().unwrap_or_default().to_owned();
        let has_files = |list: &Value| list.as_array().is_some_and(|a| !a.is_empty());
        let wanted = match kind.as_str() {
            "thread.create" => has_files(&command["initialMessage"]["attachments"]),
            "message.dispatch" | "queued-run.edit" => has_files(&command["attachments"]),
            "runtime-request.respond" => command["attachmentsByQuestionId"]
                .as_object()
                .is_some_and(|by_question| by_question.values().any(has_files)),
            _ => false,
        };
        if !wanted {
            return Ok((command, None));
        }
        let command_id = command["commandId"].as_str().unwrap_or_default().to_owned();
        let seen = self
            .db_store(move |store| store.receipt(&command_id))
            .await?;
        if seen.is_some() {
            return Ok((command, None));
        }
        let thread_id = command["threadId"].as_str().unwrap_or_default().to_owned();
        if kind == "runtime-request.respond" {
            return claim_answer_attachments(host.as_ref(), thread_id, command).await;
        }
        let slot = if kind == "thread.create" {
            &mut command["initialMessage"]["attachments"]
        } else {
            &mut command["attachments"]
        };
        let attachments = slot.take();
        if kind == "queued-run.edit" {
            // A stale view can keep a file that another client's edit dropped and deleted.
            host.check_retained_attachments(attachments.clone())
                .await
                .map_err(DispatchError::Rejected)?;
        }
        let claimed = host
            .claim_attachments(thread_id, attachments.clone())
            .await
            .map_err(DispatchError::Rejected)?;
        let copies = new_copies(&attachments, &claimed);
        let message = if kind == "thread.create" {
            &mut command["initialMessage"]
        } else {
            &mut command
        };
        remap_context(&mut message["context"], &attachments, &claimed);
        message["attachments"] = claimed;
        Ok((command, some_copies(copies)))
    }

    /// `attachment.cleanup` with `skipReferenced`: removes the files no message, answer or
    /// waiting guest message of the thread names when the effect runs. Another row may share a
    /// file, or a later edit may have taken it back.
    async fn cleanup_attachments(
        &self,
        host: &dyn EngineHost,
        thread_id: String,
        attachment_ids: Vec<String>,
    ) {
        let read = self
            .db(move |store| -> StoreResult<Vec<String>> {
                let tx = store.tx()?;
                let referenced = crate::commands::referenced_attachment_ids(&tx, &thread_id)?;
                tx.rollback();
                Ok(attachment_ids
                    .into_iter()
                    .filter(|id| !referenced.contains(id))
                    .collect())
            })
            .await;
        match read {
            Ok(unused) if !unused.is_empty() => host.delete_attachments(unused).await,
            Ok(_) => {}
            Err(error) => eprintln!("conn-engine: attachment cleanup: {error}"),
        }
    }

    async fn dispatch_claimed(
        self: &Arc<Self>,
        command: Value,
        guard: Option<crate::guard::DispatchGuard>,
        commit_gate: Option<Arc<dyn crate::guard::CommitGate>>,
    ) -> Result<(u64, bool), DispatchError> {
        let _gate = self
            .lock_thread(command["threadId"].as_str().unwrap_or_default())
            .await;
        let command_type = command["type"].as_str().unwrap_or_default().to_owned();
        let Some(command_id) = command["commandId"].as_str().map(str::to_owned) else {
            return Err(DispatchError::Rejected(
                "The command has no commandId.".into(),
            ));
        };
        let handler = if command_type == "secret_request.record" {
            Some(crate::secret_requests::record as commands::Handler)
        } else if command_type == "link_request.record" {
            Some(crate::link_requests::record as commands::Handler)
        } else if command_type == "delegated_task.remote.attach_parent" {
            Some(crate::families::attach_remote_parent as commands::Handler)
        } else if command_type == "delegated_task.remote.request"
            && !command[crate::orbit_tasks::AGENT_TURN].is_null()
        {
            Some(crate::orbit_tasks::attach_agent as commands::Handler)
        } else if command_type == "delegated_task.remote.request" {
            Some(crate::families::remote_request as commands::Handler)
        } else if command_type == "delegated_task.remote.complete" {
            Some(crate::families::remote_complete as commands::Handler)
        } else if command_type == "delegated_task.remote.stop" {
            Some(crate::families::remote_stop as commands::Handler)
        } else if command_type == "delegated_task.remote.pending" {
            Some(crate::families::remote_pending as commands::Handler)
        } else if command_type == "thread.subagent.adopt" {
            Some(crate::membership::adopt as commands::Handler)
        } else if command_type == "thread.subagent.promote" {
            Some(crate::membership::promote as commands::Handler)
        } else if command_type == "delegated_task.cancel" {
            Some(crate::families::cancel_task as commands::Handler)
        } else if command_type == "thread.pull-request-watch.sync" {
            Some(commands::pull_request_watch_sync as commands::Handler)
        } else if command_type == crate::orbit_tasks::COMMAND {
            Some(crate::orbit_tasks::sync as commands::Handler)
        } else if command_type == crate::orbit_tasks::LINK_COMMAND {
            Some(crate::orbit_tasks::link_pull_request as commands::Handler)
        } else if command_type == "thread.auto-settle"
            && !command[crate::orbit_tasks::COMPLETION].is_null()
        {
            Some(crate::orbit_tasks::settle_completion as commands::Handler)
        } else if command_type == "thread.pull-request-watch.checks-reopen" {
            Some(commands::pull_request_watch_checks_reopen as commands::Handler)
        } else {
            commands::handler(&command_type)
        };
        let Some(handler) = handler else {
            return Err(DispatchError::Rejected(
                commands::refusal(&command_type).to_owned(),
            ));
        };
        let host = self.host.clone();
        // The listing the selection admission reads, taken once per command that can carry
        // a selection.
        let listing = commands::names_selection(&command).then(|| self.provider_listing());
        self.ensure_effect_worker();
        #[cfg(test)]
        let inner = self.clone();
        let receipt_thread = receipt_thread_id(&command);
        let (outcome, locked) = self
            .db(move |store| {
                crate::store::capture_sqlite_lock(|| {
                    let key = ReceiptKey {
                        command_id: &command_id,
                        command_type: &command_type,
                        owner: ReceiptOwner::Thread(&receipt_thread),
                    };
                    if let Some(receipt) =
                        store.outcome(&command_id).map_err(CommandError::Store)?
                    {
                        let seq = replay(&key, receipt, guard.is_some())?;
                        // Upstream's `replayCommandReceipt` checks the queue again for these two.
                        let only = command["runId"].as_str();
                        match command_type.as_str() {
                            "queue.resume" | "queued-run.start" => {
                                let mut tx = store.tx().map_err(CommandError::Store)?;
                                let started =
                                    commands::start_next_queued(&mut tx, &receipt_thread, only)
                                        .map_err(CommandError::Store)?;
                                if let Err(e) = tx.enqueue(Some(&command_id), started.as_slice()) {
                                    tx.rollback();
                                    return Err(CommandError::Store(e));
                                }
                                tx.commit(None).map_err(CommandError::Store)?;
                            }
                            _ => {}
                        }
                        return Ok((seq, true));
                    }
                    let mut tx = store.tx().map_err(CommandError::Store)?;
                    if let Some(guard) = &guard
                        && let Err(error) = crate::guard::check(&tx, guard, &command)
                    {
                        tx.rollback();
                        return Err(error);
                    }
                    // A launch's admission, under the thread lock and before the decision: its
                    // refusal is not recorded, so the launch id stays usable.
                    // An Orbit delivery's wake or link is admitted here for the same reason.
                    if let Err(error) = crate::orbit_tasks::admit(&tx, &command)
                        .and_then(|()| commands::admit_launch(&tx, &command))
                        .and_then(|()| commands::admit_beside_call(&tx, &command))
                    {
                        tx.rollback();
                        return Err(error);
                    }
                    if let Some(host) = &host
                        && let Some((project, instance)) =
                            dispatch_target(&tx, &command).map_err(CommandError::Store)?
                        && !host.provider_instance_enabled(project.as_deref(), &instance)
                    {
                        tx.rollback();
                        return Err(CommandError::Rejected(format!(
                            "Provider instance \"{instance}\" is disabled for project {}.",
                            project.unwrap_or_default()
                        )));
                    }
                    // The provider admission hook (Phase 2E-4): the selection this command
                    // starts work with or saves must be one the listing allows now. Not
                    // recorded, so a corrected retry under the same id goes through.
                    if let Some(listing) = &listing
                        && let Err(error) = commands::admit_selection(&tx, &command, listing)
                    {
                        tx.rollback();
                        return Err(error);
                    }
                    match handler(&mut tx, command) {
                        Ok(effects) => {
                            // The effects commit with the command (upstream's `EventSink`), so a caller
                            // that goes away now cannot lose them.
                            #[cfg(test)]
                            inner.test_commit_pause(&command_id);
                            if let Err(e) = tx.enqueue(Some(&command_id), &effects) {
                                tx.rollback();
                                return Err(CommandError::Store(e));
                            }
                            let seq = match &commit_gate {
                                None => tx.commit(Some(&key)).map_err(CommandError::Store)?,
                                Some(commit_gate) => {
                                    // The access decision and the commit are one step.
                                    let mut pending = Some(tx);
                                    let mut committed = None;
                                    let decision = commit_gate.commit_if_open(&mut || {
                                        if let Some(tx) = pending.take() {
                                            committed = Some(tx.commit(Some(&key)));
                                        }
                                    });
                                    if let Some(tx) = pending.take() {
                                        tx.rollback();
                                    }
                                    match (decision, committed) {
                                        (crate::guard::CommitDecision::Committed, Some(result)) => {
                                            result.map_err(CommandError::Store)?
                                        }
                                        (crate::guard::CommitDecision::Paused, _) => {
                                            return Err(CommandError::Rejected(
                                                crate::guard::COMMIT_PAUSED.into(),
                                            ));
                                        }
                                        _ => {
                                            return Err(CommandError::Rejected(
                                                "The caller's access was revoked.".into(),
                                            ));
                                        }
                                    }
                                }
                            };
                            Ok((seq, false))
                        }
                        Err(e) => {
                            tx.rollback();
                            // Upstream records the refusal, so a retry gets it again instead of a second
                            // try. Refusals made before the decision (access, a disabled provider)
                            // stay open, as upstream's mode-limit refusals do.
                            if let CommandError::Rejected(refusal) = &e {
                                store
                                    .record_refusal(&key, refusal)
                                    .map_err(CommandError::Store)?;
                            }
                            Err(e)
                        }
                    }
                })
            })
            .await;
        outcome.map_err(|e| match e {
            CommandError::Rejected(message) => DispatchError::Rejected(message),
            CommandError::ThreadArchived(message) => DispatchError::ThreadArchived(message),
            CommandError::SelectionRefused(refusal) => DispatchError::SelectionRefused(refusal),
            CommandError::InVoiceCall(message) => DispatchError::InVoiceCall(message),
            CommandError::Store(message) if locked => DispatchError::StoreBusy(message),
            CommandError::Store(message) => DispatchError::Internal(message),
        })
    }

    #[cfg(test)]
    fn test_commit_pause(&self, command_id: &str) {
        let pause = {
            let mut slot = crate::lock(&self.commit_pause);
            if slot.as_ref().is_some_and(|p| p.command_id == command_id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            let _ = pause.paused.send(());
            let _ = pause.release.recv();
        }
    }
}

/// How `effect_worker::run_claimed` settles a row after [`Inner::run_effect`].
pub(crate) enum EffectSettlement {
    /// Settle the row with this outcome (`Ok(())` -> `succeeded`, `Err` -> `failed`).
    Settle(Result<(), String>),
    /// Leave the row unsettled: a rollback settles its own row in its result commit, and a
    /// turn start cut off by shutdown before provider acceptance stays running so the next
    /// process cancels it on recovery.
    LeaveUnsettled,
}

impl Inner {
    /// Runs one effect. An error is the effect's own failure, which its row records; most
    /// effects record their failures on the thread and return `Ok`.
    pub(crate) async fn run_effect(self: Arc<Self>, effect: Effect) -> EffectSettlement {
        match effect {
            Effect::StartTurn { thread_id, run_id } => {
                return self.start_turn(thread_id, run_id).await;
            }
            Effect::Rollback(request) => {
                self.rollback(request).await;
                return EffectSettlement::LeaveUnsettled;
            }
            Effect::CaptureCheckpoint { thread_id, run_id } => {
                self.capture_run(thread_id, run_id).await;
            }
            Effect::RenameThread { thread_id, title } => {
                if let Some(live) = self.live_thread(&thread_id) {
                    match live.session().rename_thread(title).await {
                        Ok(()) | Err(conn_provider::ProviderError::Unsupported { .. }) => {}
                        Err(e) => return EffectSettlement::Settle(Err(e.to_string())),
                    }
                }
            }
            Effect::StopSubagent {
                thread_id,
                provider_session_id,
                provider_thread,
                task_id,
            } => {
                let Some(live) = self.live_thread(&thread_id).filter(|live| {
                    live.session().provider_session_id().as_str() == provider_session_id
                }) else {
                    return EffectSettlement::Settle(Err(
                        "The requested native subagent has no owning provider session.".to_owned(),
                    ));
                };
                let provider_thread = match serde_json::from_value(provider_thread) {
                    Ok(provider_thread) => provider_thread,
                    Err(e) => return EffectSettlement::Settle(Err(e.to_string())),
                };
                if let Err(e) = live
                    .session()
                    .stop_task(conn_provider::StopTaskInput {
                        provider_thread,
                        task_id,
                    })
                    .await
                {
                    return EffectSettlement::Settle(Err(e.to_string()));
                }
            }
            Effect::Steer {
                thread_id,
                run_id,
                message_id,
                attempt_id,
                command_id,
                model_selection,
            } => {
                return EffectSettlement::Settle(
                    self.steer(
                        thread_id,
                        run_id,
                        message_id,
                        attempt_id,
                        command_id,
                        model_selection,
                    )
                    .await,
                );
            }
            Effect::Interrupt { thread_id, run_id } => self.interrupt(thread_id, run_id).await,
            Effect::AbandonStart { thread_id, run_id } => {
                self.abandon_start(&thread_id, &run_id).await;
            }
            Effect::StopBackgroundWork { thread_id, run_id } => {
                self.stop_background_work(thread_id, run_id).await;
            }
            Effect::Respond { thread_id, request } => self.respond(thread_id, request).await,
            // A session that still opens for a voice call is not there to close yet.
            Effect::CloseSession { thread_id } => {
                self.session_loaded(&thread_id).await;
                self.close_session(&thread_id).await;
            }
            Effect::CloseThreadSessions { thread_id } => {
                self.session_loaded(&thread_id).await;
                self.close_thread_sessions(&thread_id).await;
            }
            Effect::ApplyModelSelection {
                thread_id,
                selection,
            } => self.apply_model_selection(&thread_id, selection).await,
            Effect::CleanupAttachments {
                thread_id,
                ids,
                attachment_ids,
            } => {
                if let Some(host) = &self.host {
                    if !ids.is_empty() {
                        host.cleanup_html_attachments(ids).await;
                    }
                    if !attachment_ids.is_empty() {
                        self.cleanup_attachments(host.as_ref(), thread_id, attachment_ids)
                            .await;
                    }
                }
            }
            Effect::RemoteTaskChanged { thread_id, task_id } => {
                if let Some(host) = &self.host {
                    host.remote_task_changed(&thread_id, &task_id);
                }
            }
            Effect::ThreadClosed { thread_id, reason } => {
                // Upstream revokes an archived or deleted thread's credentials
                // (`revokeMcpCredential`), also one a shared process still holds.
                if matches!(
                    reason,
                    crate::ThreadClose::Archived | crate::ThreadClose::Deleted
                ) {
                    self.drop_kept_tools(|thread, _| thread == thread_id);
                }
                return EffectSettlement::Settle(
                    self.on_host(&thread_id, |host| {
                        host.thread_closed(&thread_id, reason.clone())
                    })
                    .await,
                );
            }
            Effect::DisableSchedules { thread_id } => {
                return EffectSettlement::Settle(
                    self.on_host(&thread_id, |host| host.disable_schedules(&thread_id))
                        .await,
                );
            }
            Effect::GenerateTitle {
                thread_id,
                request_id,
                regenerate,
            } => self.generate_title(thread_id, request_id, regenerate).await,
        }
        EffectSettlement::Settle(Ok(()))
    }

    /// Waits until no settle of the thread still has its scheduled tasks to disable.
    async fn schedules_disabled(&self, thread_id: &str) -> Result<(), String> {
        let applied = async {
            loop {
                let mut settled = std::pin::pin!(self.effect_settled.notified());
                // Listens before the read, so a row that settles after it is not missed.
                settled.as_mut().enable();
                let thread = thread_id.to_owned();
                if !self
                    .db(move |store| store.disabling_schedules(&thread))
                    .await?
                {
                    return Ok(());
                }
                settled.await;
            }
        };
        tokio::time::timeout(DISABLE_WAIT, applied)
            .await
            .unwrap_or_else(|_| Err("the thread's settlement is still being applied".into()))
    }

    /// The host's cleanup of a closed or settled thread, tried again with upstream's effect backoff (100 ms,
    /// doubling) up to [`CLOSE_ATTEMPTS`] times (`maxAttempts`); the last error is the
    /// effect's.
    async fn on_host(
        &self,
        thread_id: &str,
        cleanup: impl for<'a> Fn(&'a dyn crate::EngineHost) -> crate::BoxFuture<'a, Result<(), String>>,
    ) -> Result<(), String> {
        let Some(host) = &self.host else {
            return Ok(());
        };
        let mut attempt = 1;
        loop {
            match cleanup(host.as_ref()).await {
                Ok(()) => return Ok(()),
                Err(e) if attempt < CLOSE_ATTEMPTS => {
                    eprintln!("conn-engine: closing {thread_id} on the host failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100 << (attempt - 1))).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The root of the registered project `project_id`; `None` when this server has no row
    /// for it. Only a launch that works in the project's root or one of its managed worktrees
    /// needs it: a directory-bound thread works in its verified folder instead.
    async fn project_root(&self, project_id: &str) -> Result<Option<String>, String> {
        let project_id = project_id.to_owned();
        self.db(move |store| -> Result<Option<String>, String> {
            let tx = store.tx()?;
            let project = tx.project(&project_id);
            tx.rollback();
            Ok(project?.and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)))
        })
        .await
    }

    /// The branch checked out in the launch's project folder; `None` without a host, a
    /// project row or a branch. A directory-bound launch records no branch and never asks.
    async fn project_branch(&self, input: &Value) -> Option<String> {
        let host = self.host.as_ref()?;
        let root = self
            .project_root(input["projectId"].as_str()?)
            .await
            .ok()??;
        host.current_branch(&root).await
    }

    async fn provision_worktree(
        &self,
        thread_id: &str,
        input: &Value,
        missing_base: MissingBase,
    ) -> Result<DelegatedWorktree, (String, bool)> {
        let Some(host) = &self.host else {
            return Err(("This server cannot create worktrees.".into(), false));
        };
        // A managed worktree is made from its project's root, the one authoritative checkout
        // base. A launch without a project row has none: it is refused, never guessed from a
        // folder or a path.
        let root = self
            .project_root(input["projectId"].as_str().unwrap_or_default())
            .await
            .map_err(|e| (e, true))?
            .ok_or_else(|| ("The project does not exist.".to_owned(), false))?;
        let strategy = &input["workspaceStrategy"];
        // Shutdown cancels the setup of every thread listed here. One listed after shutdown
        // began sees the flag instead; the setup starts in this same step, so no cancel falls
        // between the two.
        crate::lock(&self.preparing).insert(thread_id.to_owned());
        let made = if self.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
            Err("The server is shutting down.".to_owned())
        } else {
            host.provision_worktree(crate::WorktreeRequest {
                thread_id: thread_id.to_owned(),
                project_id: Some(input["projectId"].as_str().unwrap_or_default().to_owned()),
                // The origin `thread.create` stamps on the thread (`launch`).
                link_origin: input.get("linkOrigin").filter(|o| o.is_object()).cloned(),
                run_setup: true,
                project_root: root.clone(),
                base_ref: strategy["baseRef"].as_str().unwrap_or("HEAD").to_owned(),
                branch: strategy["branch"].as_str().map(str::to_owned),
                start_from_origin: strategy["startFromOrigin"] == true,
                missing_base,
            })
            .await
        };
        crate::lock(&self.preparing).remove(thread_id);
        let worktree = made.map_err(|e| (e, false))?;
        Ok(DelegatedWorktree {
            thread_id: thread_id.to_owned(),
            project_root: root,
            worktree,
            delegate: false,
        })
    }

    /// TS `assertProjectWorktree`, for every client: an `existing_worktree` launch binds only
    /// one of its project's git worktrees, the root among them. It runs before the launch
    /// makes, claims or rebinds anything, on a retry too, since the path is what the thread
    /// binds.
    ///
    /// Without a project row there is no root to check the path against, so the path is
    /// refused: a worktree's base is never guessed from the path itself.
    async fn refuse_unmanaged_worktree(&self, input: &Value) -> Result<(), (String, bool)> {
        let root = self
            .project_root(input["projectId"].as_str().unwrap_or_default())
            .await
            .map_err(|e| (e, true))?;
        let path = input["workspaceStrategy"]["worktreePath"]
            .as_str()
            .unwrap_or_default();
        let managed = match &root {
            Some(root) => {
                conn_vcs::worktree::is_project_worktree(Path::new(root), Path::new(path)).await
            }
            None => false,
        };
        if managed {
            Ok(())
        } else {
            Err((UNMANAGED_WORKTREE.to_owned(), false))
        }
    }

    /// The folder a new directory-bound thread starts in (Phase 2G-3), checked before
    /// anything is made: the switch is on, the path is an existing, readable directory, and no
    /// other registered project owns it. Returns the canonical path the thread stores. Nothing
    /// here creates, registers or falls back to anything.
    async fn admit_launch_folder(
        &self,
        project_id: &str,
        folder_path: &str,
    ) -> Result<String, LaunchFailure> {
        if !self.folder_launch {
            return Err((crate::directory::FOLDER_LAUNCH_OFF.to_owned(), false).into());
        }
        let folder = crate::directory::canonical_destination_async(folder_path.to_owned())
            .await
            .map_err(|e| (e, false))?;
        self.refuse_other_owner(project_id, &folder).await?;
        Ok(folder)
    }

    /// Refuses `folder` when another live project owns it: its root, compared as written and as
    /// it resolves on disk, so a project registered through a link still owns its folder. A
    /// project registered after a thread was bound takes the folder over for new threads too.
    async fn refuse_other_owner(
        &self,
        project_id: &str,
        folder: &str,
    ) -> Result<(), LaunchFailure> {
        let folder = folder.to_owned();
        let project = project_id.to_owned();
        let others = self
            .read(move |store| store.projects_snapshot())
            .await
            .map_err(|e| (e, true))?
            .into_iter()
            .filter(|p| p["id"] != project.as_str())
            .filter_map(|p| {
                Some((
                    p["id"].as_str()?.to_owned(),
                    p["workspaceRoot"].as_str()?.to_owned(),
                ))
            })
            .collect::<Vec<_>>();
        let wanted = folder.clone();
        let owner = tokio::task::spawn_blocking(move || {
            others.into_iter().find_map(|(id, root)| {
                let lexical = crate::projects::normalize_workspace_root(&root) == wanted;
                let resolved = std::fs::canonicalize(&root)
                    .is_ok_and(|canonical| canonical.to_str() == Some(wanted.as_str()));
                (lexical || resolved).then_some(id)
            })
        })
        .await
        .map_err(|_| ("The project folder check stopped.".to_owned(), true))?;
        if let Some(owner) = owner {
            return Err(LaunchFailure {
                message: format!(
                    "The folder {folder} is the folder of project {owner}. Launch the thread \
                     in that project instead; Conn starts no thread here."
                ),
                internal: false,
                cause: Some(json!({"code": crate::FOLDER_OWNED_BY_OTHER_PROJECT})),
            });
        }
        Ok(())
    }

    /// Upstream's `replayCommandReceipt`, before the launch makes anything: a receipt proves
    /// execution only for the thread it was recorded against.
    async fn refuse_receipt_for_other_thread(
        &self,
        command_id: &str,
        thread_id: &str,
    ) -> Result<(), (String, bool)> {
        let id = command_id.to_owned();
        let receipt = self
            .db(move |store| store.outcome(&id))
            .await
            .map_err(|e| (e, true))?;
        let key = ReceiptKey {
            command_id,
            command_type: "",
            owner: ReceiptOwner::Thread(thread_id),
        };
        match receipt {
            Some(receipt) => replay(&key, receipt, false).map(drop).map_err(|e| match e {
                CommandError::Rejected(message)
                | CommandError::ThreadArchived(message)
                | CommandError::InVoiceCall(message)
                | CommandError::SelectionRefused(commands::SelectionRefusal { message, .. }) => {
                    (message, false)
                }
                CommandError::Store(message) => (message, true),
            }),
            None => Ok(()),
        }
    }

    async fn launch(
        self: &Arc<Self>,
        input: Value,
        missing_base: MissingBase,
    ) -> Result<Value, LaunchFailure> {
        let mut input = input;
        self.admit_launch(&mut input).await?;
        self.launch_admitted(input, missing_base).await
    }

    /// The launch's admission, before anything is made: the project, the provider instance's
    /// enablement and the provider admission hook. A launch already accepted passes.
    async fn admit_launch(&self, input: &mut Value) -> Result<(), LaunchFailure> {
        let command_id = input["commandId"].as_str().unwrap_or_default().to_owned();
        let thread_id = input["threadId"]
            .as_str()
            .map_or_else(|| format!("thread:{command_id}"), str::to_owned);
        let message_command_id = format!("{command_id}:initial-message");
        // `assertProviderInstanceEnabled` before anything is made. It passes a launch already
        // accepted, so a replay never depends on the provider's state now; an older build's
        // reuse left only its message's receipt.
        // The settings read behind `provider_instance_enabled` is blocking I/O: it runs with
        // the receipt lookup, off the runtime thread.
        let ids = (
            command_id.clone(),
            message_command_id.clone(),
            thread_id.clone(),
        );
        let host = self.host.clone();
        let target = (
            input["projectId"].as_str().map(str::to_owned),
            input["modelSelection"]["instanceId"]
                .as_str()
                .map(str::to_owned),
        );
        // The launch's selection passes the same admission as its `thread.create` will, before
        // a worktree is made for it.
        let listing = self.provider_listing();
        let mut selection = input["modelSelection"].clone();
        // A launch into an existing folder binds that folder, not the project's root: it needs
        // no project row here. Its folder must pass the same checks the launch runs, before
        // the project is excused; any other launch still names a project this server has.
        let launch_folder = explicit_launch_folder(input);
        let folder_bound = launch_folder.is_some();
        let (selection, rowless) = self
            .db(move |store| -> Result<_, LaunchFailure> {
                let internal = |error| (error, true);
                let accepted = store.receipt(&ids.0).map_err(internal)?.is_some()
                    || store.accepted_first_message(&ids.1, &ids.2).map_err(internal)?;
                if accepted {
                    if conn_provider::manifest::is_family(&listing, &selection)
                        && let Some(thread) = store.reader().thread(&ids.2).map_err(internal)?
                    {
                        selection = thread["modelSelection"].clone();
                    }
                    return Ok((selection, false));
                }
                let mut rowless = false;
                if let Some(project) = &target.0 {
                    let tx = store.tx().map_err(internal)?;
                    let found = tx.project(project);
                    tx.rollback();
                    if found.map_err(internal)?.is_none() {
                        if !folder_bound {
                            return Err((format!(
                                "Project {project} was not found. conn_project_list lists this environment's projects."
                            ), false).into());
                        }
                        rowless = true;
                    }
                }
                if let (Some(host), (Some(project), Some(instance))) = (host, target)
                    && !host.provider_instance_enabled(Some(&project), &instance)
                {
                    return Err((format!(
                        "Provider instance \"{instance}\" is disabled for project {project}."
                    ), false).into());
                }
                if selection.is_object() {
                    conn_provider::manifest::pin_selection(&listing, &mut selection)
                        .map_err(|why| commands::SelectionRefusal::new(
                            commands::SelectionRefusalKind::Model, why,
                        ))?;
                    commands::check_selection(&listing, &commands::normalize_model_selection(&selection))?;
                }
                Ok((selection, rowless))
            })
            .await?;
        // No project row excuses the launch only when its folder passes the launch's own
        // checks now: the switch is on, the folder exists at its canonical path and no
        // registered project owns it. Nothing is made or registered for it.
        if let (true, Some(path)) = (rowless, launch_folder) {
            let project = input["projectId"].as_str().unwrap_or_default();
            self.admit_launch_folder(project, path).await?;
        }
        input["modelSelection"] = selection;
        Ok(())
    }

    /// [`Self::launch`] after [`Self::admit_launch`] passed.
    async fn launch_admitted(
        self: &Arc<Self>,
        input: Value,
        missing_base: MissingBase,
    ) -> Result<Value, LaunchFailure> {
        let command_id = input["commandId"].as_str().unwrap_or_default().to_owned();
        let thread_id = input["threadId"]
            .as_str()
            .map_or_else(|| format!("thread:{command_id}"), str::to_owned);
        let message_command_id = format!("{command_id}:initial-message");
        // Upstream reads the `:initial-message` receipt only when the claim needs a separate first
        // message; its own dispatch replays it then.
        self.refuse_receipt_for_other_thread(&command_id, &thread_id)
            .await?;
        let strategy = &input["workspaceStrategy"];
        // A folder belongs only to an `existing_folder` launch: beside any other strategy it
        // would be ignored, and the thread would run somewhere else.
        if strategy["type"] != "existing_folder"
            && strategy.get("folderPath").is_some_and(|v| !v.is_null())
        {
            return Err(LaunchFailure::from((
                format!(
                    "folderPath belongs to an existing_folder launch, not to a `{}` launch.",
                    strategy["type"].as_str().unwrap_or("unknown")
                ),
                false,
            )));
        }
        // A thread that already exists under this id (a retry, or a reuse) keeps its folder
        // binding: only an `existing_folder` launch naming that same folder may continue it.
        let id = thread_id.clone();
        let stored_folder = self
            .db(move |store| -> Result<Option<Value>, String> {
                let tx = store.tx()?;
                let thread = tx.thread(&id);
                tx.rollback();
                Ok(thread?
                    .filter(crate::directory::is_bound)
                    .map(|t| t[crate::directory::FOLDER_FIELD].clone()))
            })
            .await
            .map_err(|e| (e, true))?;
        if stored_folder.is_some() && strategy["type"] != "existing_folder" {
            return Err(LaunchFailure::from((
                format!(
                    "Thread {thread_id} is bound to its own folder. A launch retry must name \
                     that folder with existing_folder."
                ),
                false,
            )));
        }
        let mut provisioned = None;
        let mut launch_folder = None;
        let (branch, worktree_path) = match strategy["type"].as_str() {
            // `launchBranch`: a project-folder launch that names no branch records the
            // folder's checkout, as the composer does.
            Some("root") if !strategy["branch"].is_string() => {
                (json!(self.project_branch(&input).await), Value::Null)
            }
            Some("root") => (strategy["branch"].clone(), Value::Null),
            Some("existing_worktree") => {
                self.refuse_unmanaged_worktree(&input).await?;
                (strategy["branch"].clone(), strategy["worktreePath"].clone())
            }
            // Phase 2G-3: the thread starts bound to a folder that already exists. It is
            // checked on a retry too, since the folder is what the thread binds.
            Some("existing_folder") => {
                if ["worktreePath", "baseRef", "branch", "startFromOrigin"]
                    .iter()
                    .any(|key| strategy.get(*key).is_some_and(|v| !v.is_null()))
                {
                    return Err(LaunchFailure::from((
                        "An existing_folder launch cannot also name a worktree, base or \
                         branch."
                            .to_owned(),
                        false,
                    )));
                }
                if input["reuseExistingThread"] == true {
                    return Err(LaunchFailure::from((
                        "An existing_folder launch cannot reuse an existing thread.".to_owned(),
                        false,
                    )));
                }
                let Some(path) = strategy["folderPath"].as_str() else {
                    return Err(LaunchFailure::from((
                        "An existing_folder launch needs a folderPath.".to_owned(),
                        false,
                    )));
                };
                let project = input["projectId"].as_str().unwrap_or_default();
                let folder = self.admit_launch_folder(project, path).await?;
                // A retry replays the thread it made: it must still name that thread's folder,
                // or its first message would run in a folder the caller did not choose now.
                let id = thread_id.clone();
                let existing = self
                    .db(move |store| -> Result<bool, String> {
                        let tx = store.tx()?;
                        let thread = tx.thread(&id);
                        tx.rollback();
                        Ok(thread?.is_some())
                    })
                    .await
                    .map_err(|e| (e, true))?;
                if existing && stored_folder != Some(json!(folder)) {
                    return Err(LaunchFailure::from((
                        format!(
                            "Thread {thread_id} is not bound to the folder {folder}. A launch \
                             retry must name the thread's own folder."
                        ),
                        false,
                    )));
                }
                launch_folder = Some(folder);
                (Value::Null, Value::Null)
            }
            // The worktree is made before the thread exists, so the launch answers once it is
            // ready; upstream's `prepared-run.*` progress commands stay refused.
            Some("worktree") if input["reuseExistingThread"] != true => {
                let id = command_id.clone();
                let retried = self
                    .db(move |store| store.receipt(&id))
                    .await
                    .map_err(|e| (e, true))?
                    .is_some();
                if retried {
                    // `thread.create` answers from its receipt; these values are not read.
                    (Value::Null, Value::Null)
                } else {
                    let made = self
                        .provision_worktree(&thread_id, &input, missing_base)
                        .await?;
                    let values = (json!(made.worktree.branch), json!(made.worktree.path));
                    provisioned = Some(made);
                    values
                }
            }
            other => {
                return Err(LaunchFailure::from((
                    format!(
                        "Conn Server cannot prepare a `{}` workspace yet.",
                        other.unwrap_or("unknown")
                    ),
                    false,
                )));
            }
        };
        let made_worktree = provisioned.is_some();
        let creation_source = input["creationSource"].as_str().unwrap_or("web").to_owned();
        // `ThreadLaunchService` records the launch's own actor (a scheduled task's creator).
        let created_by = input["createdBy"].as_str().unwrap_or("user").to_owned();
        let to_err = |e: DispatchError| -> LaunchFailure {
            match e {
                DispatchError::Rejected(message)
                | DispatchError::ThreadArchived(message)
                | DispatchError::InVoiceCall(message) => {
                    let text = crate::families::MODE_REFUSALS
                        .iter()
                        .find_map(|code| message.strip_prefix(code)?.strip_prefix(": "));
                    (text.map_or(message.clone(), str::to_owned), false).into()
                }
                // A first message refused by the admission hook (an accepted launch's thread,
                // whose selection the listing no longer allows) keeps its kind.
                DispatchError::SelectionRefused(refusal) => refusal.into(),
                DispatchError::Internal(message) | DispatchError::StoreBusy(message) => {
                    (message, true).into()
                }
            }
        };
        let first_message = input
            .get("initialMessage")
            .filter(|m| m.is_object())
            .map(|message| {
                let mut first = json!({
                    "messageId": message["messageId"].as_str().map_or_else(|| format!("message:{command_id}"), str::to_owned),
                    "text": message["text"],
                    "attachments": message["attachments"],
                    "modelSelection": input["modelSelection"],
                });
                if let Some(task) = message["scheduledTaskId"].as_str() {
                    first["scheduledTaskId"] = json!(task);
                }
                if message["context"].is_object() {
                    first["context"] = message["context"].clone();
                }
                if input["generateTitle"] == true {
                    first["titleSeed"] = input["title"].clone();
                }
                first
            });
        let reuse = input["reuseExistingThread"] == true;
        let resumed;
        let mut sequence = None;
        // A new thread's claim carries its first message (`ThreadLaunchService`). A reused
        // thread, or a replayed claim that carried none, takes it in a command of its own.
        let mut separate_message = reuse;
        if reuse {
            let ids = (
                command_id.clone(),
                message_command_id.clone(),
                thread_id.clone(),
            );
            let (claimed_before, sent_before) = self
                .db(move |store| -> Result<(bool, bool), String> {
                    // Only an accepted first message of this thread, with its run, is a send.
                    let sent = store.accepted_first_message(&ids.1, &ids.2)?;
                    Ok((store.receipt(&ids.0)?.is_some(), sent))
                })
                .await
                .map_err(|e| (e, true))?;
            #[cfg(test)]
            self.test_pause("launch.receipts-read").await;
            if sent_before && !claimed_before {
                // An older build sent a reused thread's first message without a claim.
                resumed = true;
            } else {
                // `validateReusableThread` runs in the claim's own write, after its receipt
                // check: an identical retry that finished first makes this one replay, and a
                // thread archived or filled since is not claimed.
                let claim = json!({
                    "type": "thread.metadata.update",
                    "commandId": command_id,
                    "threadId": thread_id,
                    "expectedEmpty": true,
                    "reuseProjectId": input["projectId"],
                    // The launch's checkout, as upstream records it on the reused thread.
                    "branch": if branch.is_string() { branch.clone() } else { Value::Null },
                    "worktreePath": worktree_path.clone(),
                });
                #[cfg(test)]
                self.test_pause("launch.before-claim").await;
                let (_, replayed) = self.dispatch_value(claim).await.map_err(to_err)?;
                resumed = replayed;
            }
        } else {
            let mut create = json!({
                "type": "thread.create",
                "commandId": command_id,
                "threadId": thread_id,
                "projectId": input["projectId"],
                "title": input["title"],
                "modelSelection": input["modelSelection"],
                "runtimeMode": input["runtimeMode"],
                "interactionMode": input["interactionMode"],
                "branch": if branch.is_string() { branch } else { Value::Null },
                "worktreePath": worktree_path,
                "createdBy": created_by,
                "creationSource": creation_source,
            });
            if let Some(folder) = &launch_folder {
                create[crate::directory::LAUNCH_FOLDER] = json!(folder);
            }
            // The link a linked caller acts for: the thread carries it (`startsThreads`).
            if let Some(origin) = input.get("linkOrigin").filter(|o| o.is_object()) {
                create["linkOrigin"] = origin.clone();
            }
            // A remote task's parent, or the local thread an agent launched it from.
            if let Some(from) = input.get("delegatedFrom").filter(|d| d.is_object()) {
                create["delegatedFrom"] = from.clone();
            }
            if let Some(first) = &first_message {
                create["initialMessage"] = first.clone();
            }
            #[cfg(test)]
            self.test_pause("launch.prepared").await;
            let created = self.dispatch_value(create).await;
            // Upstream removes a worktree that no thread recorded.
            self.settle_delegated_worktree(provisioned, &created).await;
            let (seq, replayed) = created.map_err(to_err)?;
            if replayed {
                // The id's receipt must be a launch's own `thread.create`, or its run is no
                // launch's first message.
                let id = command_id.clone();
                let kind = self
                    .db(move |store| store.outcome(&id))
                    .await
                    .map_err(|e| (e, true))?
                    .map(|receipt| receipt.command_type)
                    .unwrap_or_default();
                if kind != "thread.create" {
                    return Err(LaunchFailure::from((
                        format!(
                            "Command {command_id} was already handled as {kind} and cannot be replayed as a launch."
                        ),
                        false,
                    )));
                }
            }
            resumed = replayed;
            if first_message.is_some() {
                sequence = Some(seq);
                if replayed {
                    // An older build wrote the first message as its own command; finish
                    // that launch, or replay its message.
                    let id = command_id.clone();
                    separate_message = self
                        .db(move |store| store.created_run_status(&id))
                        .await
                        .map_err(|e| (e, true))?
                        .is_none();
                }
            }
        }
        // The claimed thread must be the launch's project before its first message is sent.
        // Its committed folder binding must be the one this launch chose, too: an overlapping
        // launch with the same ids may have committed the thread while this one prepared, and
        // a replay or reuse must not send this launch's message into another directory.
        let id = thread_id.clone();
        let claimed = self
            .db(move |store| -> Result<Option<(Value, Value)>, String> {
                let tx = store.tx()?;
                let thread = tx.thread(&id);
                tx.rollback();
                Ok(thread?.map(|t| {
                    let folder = if crate::directory::is_bound(&t) {
                        t[crate::directory::FOLDER_FIELD].clone()
                    } else {
                        Value::Null
                    };
                    (t["projectId"].clone(), folder)
                }))
            })
            .await
            .map_err(|e| (e, true))?;
        let Some((claimed_project, claimed_folder)) = claimed else {
            return Err(LaunchFailure::from((
                "Project identity changed.".into(),
                false,
            )));
        };
        if claimed_project != input["projectId"] {
            return Err(LaunchFailure::from((
                "Project identity changed.".into(),
                false,
            )));
        }
        if claimed_folder != launch_folder.as_ref().map_or(Value::Null, |f| json!(f)) {
            return Err(LaunchFailure::from((
                format!(
                    "Thread {thread_id} is bound to another folder than this launch chose. \
                     Conn sends nothing to it."
                ),
                false,
            )));
        }
        let mut resumed = resumed;
        if let Some(mut command) = first_message.filter(|_| separate_message) {
            command["type"] = json!("message.dispatch");
            command["commandId"] = json!(message_command_id);
            command["threadId"] = json!(thread_id);
            command["dispatchMode"] = json!({"type": "start_immediately"});
            command["createdBy"] = json!(created_by);
            command["creationSource"] = json!(creation_source);
            // The project check above, again in the message's own write.
            command["launchProjectId"] = input["projectId"].clone();
            if reuse {
                command["reuseProjectId"] = input["projectId"].clone();
            }
            // The checkout the claim recorded, from the claim's own event: upstream carries the
            // workspace with the accepted message.
            // A message already accepted replays from its receipt and needs none.
            let ids = (
                command_id.clone(),
                message_command_id.clone(),
                thread_id.clone(),
            );
            let (checkout, sent) = self
                .db(move |store| -> Result<(Option<Value>, bool), String> {
                    Ok((
                        store.claimed_checkout(&ids.0, &ids.2)?,
                        store.accepted_first_message(&ids.1, &ids.2)?,
                    ))
                })
                .await
                .map_err(|e| (e, true))?;
            match checkout {
                Some(path) => command["launchCheckout"] = json!({"worktreePath": path}),
                None if !sent => {
                    return Err(LaunchFailure::from((
                        "The launch's checkout cannot be recovered.".to_owned(),
                        false,
                    )));
                }
                None => {}
            }
            // Upstream limits an agent's message to the modes it launched with: a thread a replay
            // or another launch made with broader modes refuses it.
            if created_by == "agent" {
                command["modeLimit"] = json!({
                    "runtimeMode": input["runtimeMode"],
                    "interactionMode": input["interactionMode"],
                });
            }
            let (seq, replayed) = self.dispatch_value(command).await.map_err(to_err)?;
            let ids = (message_command_id.clone(), thread_id.clone());
            let ran = self
                .db(move |store| store.accepted_first_message(&ids.0, &ids.1))
                .await
                .map_err(|e| (e, true))?;
            if !ran {
                return Err(LaunchFailure::from((
                    "Initial message was accepted without a durable run.".into(),
                    false,
                )));
            }
            sequence = Some(seq);
            resumed = replayed;
        }
        // The first run is handed off (or there is none): setup's agent stage is done.
        if let (true, false, Some(host)) = (made_worktree, resumed, &self.host) {
            host.launch_committed(&thread_id);
        }
        #[cfg(test)]
        self.test_pause("launch.before-projection").await;
        let id = thread_id.clone();
        let projection = self
            .read(move |store| store.thread_projection(&id))
            .await
            .map_err(|e| (e, true))?
            .ok_or_else(|| (format!("Thread {thread_id} does not exist."), false))?;
        // The answer is for the launch's project; a thread moved since is not its thread.
        if projection["thread"]["projectId"] != input["projectId"] {
            return Err(LaunchFailure::from((
                "Project identity changed.".into(),
                false,
            )));
        }
        let mut result = json!({
            "threadId": thread_id,
            "projection": projection,
            "resumed": resumed,
        });
        if let Some(seq) = sequence {
            result["sequence"] = json!(seq);
        }
        Ok(result)
    }
}

/// The folder an `existing_folder` launch names, when its strategy names nothing else.
/// Only such a launch may bind a folder without a project row. Any other launch, a malformed
/// folder launch among them, still needs its project's row.
fn explicit_launch_folder(input: &Value) -> Option<&str> {
    let strategy = &input["workspaceStrategy"];
    if strategy["type"] != "existing_folder" || input["reuseExistingThread"] == true {
        return None;
    }
    if ["worktreePath", "baseRef", "branch", "startFromOrigin"]
        .iter()
        .any(|key| strategy.get(*key).is_some_and(|v| !v.is_null()))
    {
        return None;
    }
    strategy["folderPath"].as_str()
}

/// What a `worktree` delegate's child checkout is made from.
struct ChildCheckout {
    project_id: String,
    root: String,
    /// The parent's `linkOrigin`, which the child thread inherits.
    link_origin: Option<Value>,
}

/// Where a `worktree` delegate's parent stands, read before any checkout is made.
enum ChildBase {
    /// The parent, its running run or its project row is missing: nothing is made, and the
    /// handler refuses the command when it commits.
    None,
    /// The parent is bound to its own folder. Its children inherit that folder and never get
    /// a managed checkout, so no project row is read for it.
    BoundFolder,
    /// The parent's project root, the one authoritative base for a managed checkout.
    Managed(ChildCheckout),
}

/// The base of a `worktree` delegate's child checkout. A bound parent is told apart first; a
/// managed checkout is made only from a registered project's root, never from a path the
/// parent happens to work in.
fn child_checkout(tx: &Tx<'_>, parent_id: &str, parent_run_id: &str) -> Result<ChildBase, String> {
    let Some(parent) = tx.thread(parent_id)? else {
        return Ok(ChildBase::None);
    };
    if crate::directory::is_bound(&parent) {
        return Ok(ChildBase::BoundFolder);
    }
    if !tx
        .entity(parent_id, "runs", parent_run_id)?
        .is_some_and(|run| commands::is_active(&run))
    {
        return Ok(ChildBase::None);
    }
    let Some(project_id) = parent["projectId"].as_str() else {
        return Ok(ChildBase::None);
    };
    let root = tx
        .project(project_id)?
        .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned));
    Ok(root.map_or(ChildBase::None, |root| {
        ChildBase::Managed(ChildCheckout {
            project_id: project_id.to_owned(),
            root,
            link_origin: parent.get("linkOrigin").filter(|o| o.is_object()).cloned(),
        })
    }))
}

/// A contract error the engine builds. When the contract no longer accepts its shape, the
/// caller gets an internal error with the reason instead of a stopped server.
pub(crate) fn contract_error<E: serde::de::DeserializeOwned>(value: Value) -> Result<E, String> {
    let message = value["message"].as_str().unwrap_or_default().to_owned();
    from_json(value)
        .map_err(|e| format!("conn-engine built an error the contract rejects ({e}): {message}"))
}

/// `Rejected` with a contract error, or `Internal` when it does not fit the contract.
pub(crate) fn rejected<E>(built: Result<E, String>) -> EngineError<E> {
    match built {
        Ok(error) => EngineError::Rejected(error),
        Err(message) => EngineError::Internal(message),
    }
}

/// Upstream's generic dispatch failure texts (`GENERIC_ERROR_PREFIXES` in `UserFacingErrors.ts`).
const GENERIC_DISPATCH_PREFIXES: [&str; 3] = [
    "Failed to dispatch orchestration V2 command",
    "Failed to dispatch orchestration command ",
    "Provider adapter failed while dispatching orchestration command ",
];

/// The thread a command's receipt is kept for: upstream's `commandThreadId`.
fn receipt_thread_id(command: &Value) -> String {
    let field = match command["type"].as_str().unwrap_or_default() {
        "thread.fork" | "thread.merge_back" => "targetThreadId",
        "delegated_task.request"
        | "delegated_task.remote.request"
        | "delegated_task.remote.complete"
        | "delegated_task.remote.stop"
        | "delegated_task.remote.pending"
        | "delegated_task.wake-policy"
        | "delegated_task.completion-delivery.acknowledge"
        | "delegated_task.completion-delivery.dispose"
        | "thread.created.record" => "parentThreadId",
        _ => "threadId",
    };
    command[field].as_str().unwrap_or_default().to_owned()
}

/// A retried command's answer from its receipt (`replayCommandReceipt`): the refusal again,
/// or a conflict when the id was handled for something else, else the sequence it answered.
/// A receipt from before owners (schema 4) is refused, never run again.
fn replay(key: &ReceiptKey<'_>, receipt: Receipt, guarded: bool) -> Result<u64, CommandError> {
    if let Some(refusal) = receipt.refusal {
        return Err(CommandError::Rejected(format!(
            "Command {} was previously rejected: {refusal}",
            key.command_id
        )));
    }
    let ReceiptOwner::Thread(thread) = key.owner else {
        return Ok(receipt.sequence);
    };
    match receipt.owner {
        Some(StoredOwner::Thread(handled)) if handled == thread => {}
        Some(StoredOwner::Thread(handled)) => {
            return Err(CommandError::Rejected(format!(
                "Command {} was already handled for thread {handled} and cannot be replayed for {thread}.",
                key.command_id
            )));
        }
        Some(StoredOwner::Project(_)) => {
            return Err(CommandError::Rejected(
                "Conflicting receipt is not a thread command receipt.".into(),
            ));
        }
        None => {
            return Err(CommandError::Rejected(format!(
                "Command {} was handled before receipts named their owner; it cannot be replayed for {thread}.",
                key.command_id
            )));
        }
    }
    if guarded {
        // A guarded caller never gets a second accept for one command.
        return Err(CommandError::Rejected(
            "The command was already accepted.".into(),
        ));
    }
    Ok(receipt.sequence)
}

/// A refused dispatch as the contract's error. An archive refusal names upstream's
/// `ThreadManagementThreadArchivedError` as its `cause`, so `/mcp` can tell it apart.
fn dispatch_refusal(command: &Value, error: DispatchError) -> EngineError<DispatchCommandError> {
    let body = |message: &str| {
        dispatch_error_body(
            command["commandId"].as_str().unwrap_or(""),
            command["type"].as_str().unwrap_or(""),
            message,
        )
    };
    match error {
        DispatchError::Rejected(message) => rejected(contract_error(body(&message))),
        DispatchError::ThreadArchived(message) => {
            let mut body = body(&message);
            body["cause"] = json!({
                "_tag": crate::THREAD_ARCHIVED_ERROR,
                "threadId": command["threadId"],
            });
            rejected(contract_error(body))
        }
        DispatchError::SelectionRefused(refusal) => {
            let mut body = body(&refusal.message);
            body["cause"] = selection_refused_cause(refusal.kind);
            rejected(contract_error(body))
        }
        DispatchError::InVoiceCall(message) => {
            let mut body = body(&message);
            body["cause"] = json!({
                "_tag": crate::IN_VOICE_CALL_ERROR,
                "threadId": command["threadId"],
                "retryable": true,
            });
            rejected(contract_error(body))
        }
        DispatchError::Internal(message) | DispatchError::StoreBusy(message) => {
            EngineError::Internal(message)
        }
    }
}

/// The `cause` of a dispatch or launch error that the provider admission hook refused: its
/// [`crate::SELECTION_REFUSED_ERROR`] tag and the refused part.
fn selection_refused_cause(kind: commands::SelectionRefusalKind) -> Value {
    json!({"_tag": crate::SELECTION_REFUSED_ERROR, "refusal": kind.tag()})
}

/// An `OrchestrationV2DispatchCommandError` as upstream's `ws.ts` builds it: a user-facing reason
/// is both the `message` and the `detail`; without one, the generic message and no `detail`.
fn dispatch_error_body(command_id: &str, command_type: &str, reason: &str) -> Value {
    let reason = reason.trim();
    let user_facing = (!reason.is_empty()
        && !GENERIC_DISPATCH_PREFIXES
            .iter()
            .any(|prefix| reason.starts_with(prefix)))
    .then_some(reason);
    let mut body = json!({
        "_tag": "OrchestrationV2DispatchCommandError",
        "commandId": command_id,
        "commandType": command_type,
        "message": user_facing.unwrap_or(GENERIC_DISPATCH_PREFIXES[0]),
    });
    if let Some(detail) = user_facing {
        body["detail"] = json!(detail);
    }
    body
}

fn projection_error(
    thread_id: &str,
    message: impl Into<String>,
) -> Result<GetThreadProjectionError, String> {
    contract_error(json!({
        "_tag": "OrchestrationV2GetThreadProjectionError",
        "threadId": thread_id,
        "message": message.into(),
    }))
}

impl Engine for SqliteEngine {
    fn schedules_disabled<'a>(&'a self, thread_id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(self.inner.schedules_disabled(thread_id))
    }

    fn create_thread_in_folder(
        &self,
        command: Command,
        folder: String,
    ) -> BoxFuture<'_, Result<DispatchCommandResult, EngineError<DispatchCommandError>>> {
        Box::pin(async move {
            let mut command = to_json(&command);
            let refuse = |command: &Value, message: String| {
                Err(dispatch_refusal(command, DispatchError::Rejected(message)))
            };
            if command["type"] != "thread.create" {
                return refuse(&command, "Only a new thread can start in a folder.".into());
            }
            let project = command["projectId"].as_str().unwrap_or_default().to_owned();
            let checked = match self.inner.admit_launch_folder(&project, &folder).await {
                Ok(checked) => checked,
                Err(e) if e.internal => return Err(EngineError::Internal(e.message)),
                Err(e) => return refuse(&command, e.message),
            };
            // The child binds the parent's exact folder: one that now resolves elsewhere is
            // not followed.
            if checked != folder {
                return refuse(
                    &command,
                    format!(
                        "The folder {folder} now resolves to {checked}. Conn will not start \
                         the thread there."
                    ),
                );
            }
            command[crate::directory::LAUNCH_FOLDER] = json!(checked);
            match self.inner.dispatch_value(command.clone()).await {
                Ok((sequence, _)) => from_json(json!({"sequence": sequence}))
                    .map_err(|e| EngineError::Internal(e.to_string())),
                Err(error) => Err(dispatch_refusal(&command, error)),
            }
        })
    }

    fn thread_folder(&self, thread_id: &str) -> BoxFuture<'_, Result<Option<String>, String>> {
        let id = thread_id.to_owned();
        Box::pin(async move {
            let thread = self
                .inner
                .read(move |store| store.thread_record(&id))
                .await?;
            match thread {
                Some(thread) => crate::directory::bound_folder(&thread).await,
                None => Ok(None),
            }
        })
    }

    fn thread_worktree(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Option<crate::ThreadWorktree>, String>> {
        let id = thread_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| -> StoreResult<Option<crate::ThreadWorktree>> {
                    let Some(thread) = store.thread_record(&id)? else {
                        return Ok(None);
                    };
                    // A bound folder is never a managed checkout, even beside a stray
                    // `worktreePath`: nothing restores or owns it.
                    if crate::directory::is_bound(&thread) {
                        return Ok(None);
                    }
                    let Some(worktree_path) = thread["worktreePath"].as_str() else {
                        return Ok(None);
                    };
                    let project_root = match thread["projectId"].as_str() {
                        Some(project) => store
                            .project(project)?
                            .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned)),
                        None => None,
                    };
                    Ok(Some(crate::ThreadWorktree {
                        worktree_path: worktree_path.to_owned(),
                        branch: thread["branch"].as_str().map(str::to_owned),
                        project_root,
                    }))
                })
                .await
        })
    }

    fn workspace_lease<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFuture<'a, Option<conn_vcs::locks::WorkspaceLock<'a>>> {
        Box::pin(async move {
            match &self.inner.checkpoints {
                Some(locks) => Some(locks.workspace(root).await),
                None => None,
            }
        })
    }

    fn provider_instance_enabled(&self, project_id: &str, instance_id: &str) -> bool {
        self.inner
            .host
            .as_ref()
            .is_none_or(|host| host.provider_instance_enabled(Some(project_id), instance_id))
    }
    fn claim_settle_script<'a>(
        &'a self,
        thread_id: &'a str,
        settled_at: &'a str,
    ) -> BoxFuture<'a, Result<bool, String>> {
        let (thread_id, settled_at) = (thread_id.to_owned(), settled_at.to_owned());
        Box::pin(async move {
            self.inner
                .db(move |store| store.claim_settle_script(&thread_id, &settled_at))
                .await
        })
    }

    fn has_receipt<'a>(&'a self, command_id: &'a str) -> BoxFuture<'a, Result<bool, String>> {
        let command_id = command_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.receipt(&command_id).map(|r| r.is_some()))
                .await
        })
    }

    fn created_run_status<'a>(
        &'a self,
        command_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        let command_id = command_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.created_run_status(&command_id))
                .await
        })
    }

    fn record_link_request(&self, mut input: Value) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let Some(fields) = input.as_object_mut() else {
                return Err("Invalid link request.".into());
            };
            fields.insert("type".into(), json!("link_request.record"));
            self.inner
                .dispatch_value(input)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn sync_pull_request_watch(&self, mut command: Value) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let Some(fields) = command.as_object_mut() else {
                return Err("Invalid pull request watch sync.".into());
            };
            fields.insert("type".into(), json!("thread.pull-request-watch.sync"));
            self.inner
                .dispatch_value(command)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn sync_orbit_task(
        &self,
        thread_id: &str,
        sync: crate::OrbitTaskSync,
    ) -> BoxFuture<'_, Result<Option<crate::OrbitTasksSynced>, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let outcome = self.inner.dispatch_value(sync.command(&thread_id)).await;
            let synced = self
                .inner
                .read(move |store| store.orbit_task_synced(&thread_id, &sync))
                .await?;
            match (synced, outcome) {
                (None, _) => Ok(None),
                (Some(_), Err(error)) => Err(error.to_string()),
                (synced, Ok(_)) => Ok(synced),
            }
        })
    }

    fn link_orbit_pull_request(
        &self,
        thread_id: &str,
        key: &conn_source_control_core::registry::thread_keys::ThreadPullRequestKey,
        url: &str,
        sync: &crate::OrbitTaskSync,
    ) -> BoxFuture<'_, Result<bool, String>> {
        let command = crate::orbit_tasks::link_command(thread_id, key, url, sync);
        Box::pin(async move {
            match self.inner.dispatch_value(command).await {
                Ok(_) => Ok(true),
                Err(DispatchError::Rejected(why)) if why == crate::orbit_tasks::SUPERSEDED => {
                    Ok(false)
                }
                Err(error) => Err(error.to_string()),
            }
        })
    }

    fn post_orbit_wake(
        &self,
        command: Command,
        sync: &crate::OrbitTaskSync,
        event_key: &str,
        lasting: Option<&str>,
    ) -> BoxFuture<'_, Result<crate::OrbitWakeOutcome, EngineError<DispatchCommandError>>> {
        let is_message = matches!(command, Command::MessageDispatch(_));
        let mut message = to_json(&command);
        crate::orbit_tasks::mark_wake(&mut message, sync, event_key, lasting);
        Box::pin(async move {
            if !is_message {
                return Err(EngineError::Internal("expected message.dispatch".into()));
            }
            match self.inner.dispatch_value(message.clone()).await {
                Ok((_, false)) => Ok(crate::OrbitWakeOutcome::Posted),
                Ok((_, true)) => Ok(crate::OrbitWakeOutcome::AlreadyDelivered),
                Err(DispatchError::Rejected(why)) if why == crate::orbit_tasks::DELIVERED => {
                    Ok(crate::OrbitWakeOutcome::AlreadyDelivered)
                }
                Err(DispatchError::Rejected(why)) if why == crate::orbit_tasks::SUPERSEDED => {
                    Ok(crate::OrbitWakeOutcome::Superseded)
                }
                Err(error) => Err(dispatch_refusal(&message, error)),
            }
        })
    }

    fn attach_orbit_agent(
        &self,
        thread_id: &str,
        sync: &crate::OrbitTaskSync,
        turn: &crate::OrbitAgentTurn,
        label: &str,
        result: Option<&crate::OrbitResult>,
    ) -> BoxFuture<'_, Result<Option<String>, String>> {
        let command = turn.command(thread_id, sync, label, result);
        let (thread_id, turn) = (thread_id.to_owned(), turn.clone());
        Box::pin(async move {
            match self.inner.dispatch_value(command).await {
                Ok(_) => {}
                Err(DispatchError::Rejected(why)) if why == crate::orbit_tasks::SUPERSEDED => {
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            }
            let rows = self.subagent_rows(&thread_id).await?;
            Ok(turn
                .followed(&rows)
                .and_then(|row| row["id"].as_str().map(str::to_owned)))
        })
    }

    fn pending_orbit_settlements(
        &self,
    ) -> BoxFuture<'_, Result<Vec<(crate::OrbitCompletion, String)>, String>> {
        Box::pin(async move {
            self.inner
                .read(|store| store.pending_orbit_settlements())
                .await
        })
    }

    fn orbit_settle_target(
        &self,
        completion: &crate::OrbitCompletion,
    ) -> BoxFuture<'_, Result<Option<crate::OrbitSettleTarget>, String>> {
        let completion = completion.clone();
        Box::pin(async move {
            self.inner
                .read(move |store| store.orbit_settle_target(&completion))
                .await
        })
    }

    fn orbit_wake_origin_run(
        &self,
        completion: &crate::OrbitCompletion,
    ) -> BoxFuture<'_, Result<Option<String>, String>> {
        let completion = completion.clone();
        Box::pin(async move {
            self.inner
                .read(move |store| store.orbit_wake_origin_run(&completion))
                .await
        })
    }

    fn await_orbit_settle_target(
        &self,
        completion: &crate::OrbitCompletion,
    ) -> BoxFuture<'_, Result<Option<crate::OrbitSettleTarget>, String>> {
        let completion = completion.clone();
        Box::pin(async move {
            loop {
                let mut settled = std::pin::pin!(self.inner.effect_settled.notified());
                let mut shutdown = std::pin::pin!(self.inner.shutdown_wake.notified());
                // Listen before reading, so a settlement or shutdown right after is not missed.
                settled.as_mut().enable();
                shutdown.as_mut().enable();
                if self
                    .inner
                    .engine_dropped
                    .load(std::sync::atomic::Ordering::SeqCst)
                    || self
                        .inner
                        .shutting_down
                        .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Ok(None);
                }
                let check = completion.clone();
                let (target, steer_pending) = self
                    .inner
                    .read(move |store| store.orbit_settle_state(&check))
                    .await?;
                if !steer_pending {
                    return Ok(target);
                }
                tokio::select! {
                    () = settled => {}
                    () = shutdown => return Ok(None),
                }
            }
        })
    }

    fn keep_orbit_completion(
        &self,
        completion: &crate::OrbitCompletion,
        run_id: &str,
    ) -> BoxFuture<'_, Result<bool, String>> {
        let completion = completion.clone();
        let run_id = run_id.to_owned();
        Box::pin(async move {
            self.inner
                .write(move |tx| crate::orbit_tasks::keep_completion(tx, &completion, &run_id))
                .await
        })
    }

    fn settle_orbit_completion(
        &self,
        completion: &crate::OrbitCompletion,
        latest_run_id: Option<&str>,
    ) -> BoxFuture<'_, Result<(), String>> {
        let command = completion.command(latest_run_id);
        Box::pin(async move {
            self.inner
                .dispatch_value(command)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn remote_task(&self, command: Value) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if !matches!(
                command["type"].as_str(),
                Some(
                    "delegated_task.remote.attach_parent"
                        | "delegated_task.remote.request"
                        | "delegated_task.remote.complete"
                        | "delegated_task.remote.stop"
                        | "delegated_task.remote.pending"
                )
            ) {
                return Err("Not a remote task command.".into());
            }
            self.inner
                .dispatch_value(command)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn subagent_membership(&self, command: Value) -> BoxFuture<'_, Result<(), EngineError<Value>>> {
        Box::pin(async move {
            if !matches!(
                command["type"].as_str(),
                Some("thread.subagent.adopt" | "thread.subagent.promote")
            ) {
                return Err(EngineError::Rejected(
                    json!({"message": "Not a subagent membership command."}),
                ));
            }
            self.inner
                .dispatch_value(command)
                .await
                .map(|_| ())
                .map_err(|e| match e {
                    DispatchError::Rejected(message)
                    | DispatchError::ThreadArchived(message)
                    | DispatchError::InVoiceCall(message)
                    | DispatchError::SelectionRefused(commands::SelectionRefusal {
                        message, ..
                    }) => {
                        let refusal = crate::families::MODE_REFUSALS.iter().find_map(|code| {
                            let text = message.strip_prefix(code)?.strip_prefix(": ")?;
                            Some(json!({"code": code, "message": text}))
                        });
                        EngineError::Rejected(
                            refusal.unwrap_or_else(|| json!({"code": null, "message": message})),
                        )
                    }
                    DispatchError::Internal(message) | DispatchError::StoreBusy(message) => {
                        EngineError::Internal(message)
                    }
                })
        })
    }

    fn cancel_delegated_task(
        &self,
        mut command: Value,
    ) -> BoxFuture<'_, Result<(), EngineError<Value>>> {
        Box::pin(async move {
            command["type"] = json!("delegated_task.cancel");
            self.inner
                .dispatch_value(command)
                .await
                .map(|_| ())
                .map_err(|e| match e {
                    DispatchError::Rejected(message)
                    | DispatchError::ThreadArchived(message)
                    | DispatchError::InVoiceCall(message)
                    | DispatchError::SelectionRefused(commands::SelectionRefusal {
                        message, ..
                    }) => {
                        let refusal = crate::families::MODE_REFUSALS.iter().find_map(|code| {
                            let text = message.strip_prefix(code)?.strip_prefix(": ")?;
                            Some(json!({"code": code, "message": text}))
                        });
                        EngineError::Rejected(
                            refusal.unwrap_or_else(|| json!({"code": null, "message": message})),
                        )
                    }
                    DispatchError::Internal(message) | DispatchError::StoreBusy(message) => {
                        EngineError::Internal(message)
                    }
                })
        })
    }

    fn subagent_rows(&self, thread_id: &str) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.entities(&thread_id, "subagents"))
                .await
        })
    }

    fn open_remote_tasks(
        &self,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<(String, String)>, String>> {
        Box::pin(async move {
            self.inner
                .read(move |store| store.open_remote_tasks(limit))
                .await
        })
    }

    fn record_secret_request(&self, mut input: Value) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let Some(fields) = input.as_object_mut() else {
                return Err("Invalid secret request.".into());
            };
            fields.insert("type".into(), json!("secret_request.record"));
            self.inner
                .dispatch_value(input)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn message_accepted(
        &self,
        thread_id: &str,
        command_id: &str,
    ) -> BoxFuture<'_, Result<Option<bool>, String>> {
        let (thread, command) = (thread_id.to_owned(), command_id.to_owned());
        Box::pin(async move {
            self.inner
                .read(move |store| {
                    if !store.thread_exists(&thread)? {
                        return Ok(None);
                    }
                    store.accepted_first_message(&command, &thread).map(Some)
                })
                .await
        })
    }

    fn dispatch_message_once(
        &self,
        command: Command,
    ) -> BoxFuture<'_, Result<bool, EngineError<DispatchCommandError>>> {
        Box::pin(async move {
            if !matches!(command, Command::MessageDispatch(_)) {
                return Err(EngineError::Internal("expected message.dispatch".into()));
            }
            let message = to_json(&command);
            self.inner
                .dispatch_value(message.clone())
                .await
                .map(|(_, replay)| !replay)
                .map_err(|error| dispatch_refusal(&message, error))
        })
    }

    fn dispatch(
        &self,
        command: Command,
    ) -> BoxFuture<'_, Result<DispatchCommandResult, EngineError<DispatchCommandError>>> {
        Box::pin(async move {
            let command = to_json(&command);
            // A worktree delegate makes a checkout before its command commits: that runs on its
            // own task, so a caller that goes away cannot leave the checkout behind.
            let outcome = if command["type"] == "delegated_task.request"
                && command["workspaceStrategy"]["type"] == "worktree"
            {
                let inner = self.inner.clone();
                let detached = command.clone();
                tokio::spawn(async move { inner.dispatch_value(detached).await })
                    .await
                    .map_err(|e| DispatchError::Internal(format!("dispatch ended: {e}")))
                    .and_then(|outcome| outcome)
            } else {
                self.inner.dispatch_value(command.clone()).await
            };
            match outcome {
                Ok((sequence, _)) => from_json(json!({"sequence": sequence}))
                    .map_err(|e| EngineError::Internal(e.to_string())),
                Err(error) => Err(dispatch_refusal(&command, error)),
            }
        })
    }

    fn dispatch_within_modes(
        &self,
        command: Command,
        limit: Value,
    ) -> BoxFuture<'_, Result<u64, EngineError<Value>>> {
        Box::pin(async move {
            let mut command = to_json(&command);
            if command["type"] != "message.dispatch" || !limit.is_object() {
                return Err(EngineError::Internal(
                    "a mode limit needs a message.dispatch".into(),
                ));
            }
            command["modeLimit"] = limit;
            match self.inner.dispatch_value(command).await {
                Ok((sequence, _)) => Ok(sequence),
                Err(
                    DispatchError::Rejected(message)
                    | DispatchError::ThreadArchived(message)
                    | DispatchError::InVoiceCall(message)
                    | DispatchError::SelectionRefused(commands::SelectionRefusal { message, .. }),
                ) => {
                    let refusal = crate::families::MODE_REFUSALS.iter().find_map(|code| {
                        let text = message.strip_prefix(code)?.strip_prefix(": ")?;
                        Some(json!({"code": code, "message": text}))
                    });
                    Err(EngineError::Rejected(refusal.unwrap_or_else(
                        || json!({"code": null, "message": message}),
                    )))
                }
                Err(DispatchError::Internal(message) | DispatchError::StoreBusy(message)) => {
                    Err(EngineError::Internal(message))
                }
            }
        })
    }

    fn thread_usage(&self, thread_id: &str) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_usage(&thread_id))
                .await
        })
    }

    fn thread_run(
        &self,
        thread_id: &str,
        run_id: &str,
    ) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let (thread_id, run_id) = (thread_id.to_owned(), run_id.to_owned());
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_run(&thread_id, &run_id))
                .await
        })
    }

    fn thread_line_diff(&self, thread_id: &str) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move { self.inner.line_diff(&thread_id).await })
    }

    fn thread_workspace_line_diff(
        &self,
        thread_id: &str,
        base: &str,
    ) -> BoxFuture<'_, Result<crate::WorkspaceLineDiff, String>> {
        let (thread_id, base) = (thread_id.to_owned(), base.to_owned());
        Box::pin(async move { self.inner.workspace_line_diff(&thread_id, &base).await })
    }

    fn task_history_export(
        &self,
        thread_id: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> BoxFuture<'_, Result<crate::task_history::TaskHistoryPage, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.task_history_export(&thread_id, cursor.as_deref(), limit))
                .await
        })
    }

    fn task_history_children(
        &self,
        thread_id: &str,
        environment_id: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> BoxFuture<'_, Result<crate::task_history::TaskHistoryPage, String>> {
        let thread_id = thread_id.to_owned();
        let environment_id = environment_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| {
                    store.task_history_children(
                        &thread_id,
                        &environment_id,
                        cursor.as_deref(),
                        limit,
                    )
                })
                .await
        })
    }

    fn thread_ever_deleted(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, String>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_ever_deleted(&thread_id))
                .await
        })
    }

    fn dispatch_guarded(
        &self,
        command: Command,
        guard: crate::guard::DispatchGuard,
        commit_gate: Option<Arc<dyn crate::guard::CommitGate>>,
    ) -> BoxFuture<'_, Result<DispatchCommandResult, EngineError<DispatchCommandError>>> {
        Box::pin(async move {
            let command = to_json(&command);
            // The dispatch runs on its own task: once the store committed, its effects start
            // even if the caller is gone (a dropped socket aborts the caller's task).
            let inner = self.inner.clone();
            let detached = command.clone();
            let outcome = tokio::spawn(async move {
                inner
                    .dispatch_value_guarded(detached, Some(guard), commit_gate)
                    .await
            })
            .await
            .map_err(|e| DispatchError::Internal(format!("guarded dispatch ended: {e}")))
            .and_then(|outcome| outcome);
            match outcome {
                Ok((sequence, _)) => from_json(json!({"sequence": sequence}))
                    .map_err(|e| EngineError::Internal(e.to_string())),
                Err(error) => Err(dispatch_refusal(&command, error)),
            }
        })
    }

    fn subscribe_shell(
        &self,
        input: SubscribeShellInput,
    ) -> BoxFuture<
        '_,
        Result<
            Subscription<ShellStreamItem, GetShellSnapshotError>,
            EngineError<GetShellSnapshotError>,
        >,
    > {
        Box::pin(streams::subscribe_shell(
            self.inner.clone(),
            to_json(&input),
        ))
    }

    fn subscribe_command_events(
        &self,
    ) -> BoxFuture<'_, Result<tokio::sync::mpsc::Receiver<(String, Value)>, String>> {
        Box::pin(streams::subscribe_command_events(self.inner.clone()))
    }

    fn subscribe_thread(
        &self,
        input: SubscribeThreadInput,
    ) -> BoxFuture<
        '_,
        Result<
            Subscription<ThreadStreamItem, GetThreadProjectionError>,
            EngineError<GetThreadProjectionError>,
        >,
    > {
        Box::pin(streams::subscribe_thread(
            self.inner.clone(),
            to_json(&input),
        ))
    }

    fn launch_thread_with(
        &self,
        input: Value,
        missing_base: MissingBase,
    ) -> BoxFuture<'_, Result<Value, EngineError<Value>>> {
        Box::pin(async move {
            // A failed settings load is retried before admission; the provider check runs in
            // the launch's own write, so a replay still succeeds after the provider is off.
            if let Some(host) = &self.inner.host {
                host.refresh_settings().await;
            }
            // The launch runs on its own task, as a worktree delegate's dispatch does: once it
            // made a worktree or began a claim, a caller that goes away cannot skip its commit
            // or its cleanup (upstream runs those parts uninterruptibly).
            let inner = self.inner.clone();
            let detached = input.clone();
            tokio::spawn(async move {
                let _admitted = inner.launches.read().await;
                if inner
                    .shutting_down
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(("The server is shutting down.".to_owned(), false).into());
                }
                inner.launch(detached, missing_base).await
            })
            .await
            .unwrap_or_else(|e| Err((format!("launch ended: {e}"), true).into()))
            .map_err(|failure| {
                if failure.internal {
                    return EngineError::Internal(failure.message);
                }
                let mut error = json!({
                    "_tag": "OrchestrationV2ThreadLaunchError",
                    "commandId": input["commandId"],
                    "projectId": input["projectId"],
                    "message": failure.message,
                });
                if let Some(cause) = failure.cause {
                    error["cause"] = cause;
                }
                EngineError::Rejected(error)
            })
        })
    }

    fn get_thread_projection(
        &self,
        thread_id: ThreadId,
    ) -> BoxFuture<'_, Result<Value, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            let id = thread_id.0.clone();
            match self
                .inner
                .read(move |store| store.thread_projection(&id))
                .await
            {
                Ok(Some(projection)) => Ok(projection),
                Ok(None) => Err(rejected(projection_error(
                    thread_id.as_str(),
                    format!("Thread {thread_id} does not exist."),
                ))),
                Err(e) => Err(EngineError::Internal(e)),
            }
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.inner
                .shutting_down
                .store(true, std::sync::atomic::Ordering::SeqCst);
            // Synchronously close the steer gate on the very first poll of `shutdown()`, before
            // any `.await`, so no new fallback commit or `steer_turn` can be admitted after
            // `shutdown()` begins; then asynchronously await any already-admitted commit.
            let has_in_flight = self.inner.steer_commit_gate.close_for_shutdown();
            self.inner.shutdown_wake.notify_waiters();
            self.inner.effects_wake.notify_one();
            if has_in_flight {
                self.inner.steer_commit_gate.wait_drained().await;
            }
            // No launch starts after the flag. Admitted ones get their worktree setup
            // cancelled (conn-vcs removes what it made) and a grace to commit or clean up, as
            // Upstream closes its preparation scope. A worktree a crash leaves stays on disk, as
            // with upstream.
            let preparing: Vec<String> =
                crate::lock(&self.inner.preparing).iter().cloned().collect();
            if let Some(host) = &self.inner.host {
                for thread_id in &preparing {
                    host.cancel_preparation(thread_id);
                }
            }
            if tokio::time::timeout(self.inner.launch_grace, self.inner.launches.write())
                .await
                .is_err()
            {
                eprintln!(
                    "conn-engine: a launch was still running when shutdown's grace ended; its worktree may stay"
                );
            }
            self.inner.close_all_sessions().await;
            // Let any in-flight `provider-turn.start` whose provider already accepted the turn
            // settle its outbox row before drop fences the store; otherwise the next start
            // cancels that row and treats the accepted turn as unaccepted.
            if tokio::time::timeout(
                self.inner.launch_grace,
                self.inner.active_turn_starts.write(),
            )
            .await
            .is_err()
            {
                eprintln!(
                    "conn-engine: a turn start was still settling when shutdown's grace ended"
                );
            }
        })
    }

    fn begin_shutdown(&self) {
        self.inner
            .shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.shutdown_wake.notify_waiters();
        self.inner.effects_wake.notify_one();
    }

    fn await_background_tasks(
        &self,
        thread_id: ThreadId,
        task_ids: Vec<String>,
        awaited: bool,
    ) -> BoxFuture<'_, Result<crate::BackgroundWait, crate::BackgroundWaitError>> {
        Box::pin(
            self.inner
                .await_background_tasks(thread_id.0, task_ids, awaited),
        )
    }

    fn methods(&self) -> &'static [&'static str] {
        crate::calls::METHODS
    }

    fn start_voice_call(
        &self,
        input: crate::StartVoiceCall,
    ) -> Subscription<crate::VoiceCallEvent, crate::VoiceCallRefusal> {
        self.inner.start_voice_call(input)
    }

    fn stop_voice_call(
        &self,
        owner: u64,
        thread_id: &str,
        call_id: &str,
    ) -> Result<(), crate::VoiceCallRefusal> {
        self.inner.stop_voice_call(owner, thread_id, call_id)
    }

    fn call(&self, method: &str, input: Value) -> BoxFuture<'_, Result<Value, EngineError<Value>>> {
        Box::pin(crate::calls::call(
            self.inner.clone(),
            method.to_owned(),
            input,
        ))
    }

    fn open_stream(
        &self,
        method: &str,
        input: Value,
    ) -> BoxFuture<'_, Result<Subscription<Value, Value>, EngineError<Value>>> {
        Box::pin(crate::calls::open_stream(
            self.inner.clone(),
            method.to_owned(),
            input,
        ))
    }

    fn shell_snapshot(&self) -> BoxFuture<'_, Result<Value, EngineError<GetShellSnapshotError>>> {
        Box::pin(async move {
            self.inner
                .read(|store| store.shell_snapshot())
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn http_shell_snapshot(
        &self,
        options: crate::HttpShellQuery,
    ) -> BoxFuture<'_, Result<Option<Value>, EngineError<GetShellSnapshotError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| -> Result<Option<Value>, String> {
                    if let Some(after) = options.resume_from
                        && store.shell_resumable(after)?
                    {
                        return Ok(None);
                    }
                    store
                        .shell_snapshot_trimmed(
                            options.omit_idle_subagents,
                            options.omit_older_settled,
                        )
                        .map(Some)
                })
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn working_threads(&self) -> BoxFuture<'_, Result<Vec<crate::WorkingThread>, String>> {
        Box::pin(async move { self.inner.read(|store| store.working_threads()).await })
    }

    fn bound_folders(&self) -> BoxFuture<'_, Result<Vec<String>, String>> {
        Box::pin(async move { self.inner.read(|store| store.bound_folders()).await })
    }

    fn work_checkouts(&self) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            self.inner
                .read(|store| {
                    let projects = store.projects_snapshot()?;
                    let threads = store.work_threads()?;
                    Ok(serde_json::json!({"projects": projects, "threads": threads}))
                })
                .await
        })
    }

    fn projects_snapshot(
        &self,
    ) -> BoxFuture<'_, Result<Vec<Value>, EngineError<GetShellSnapshotError>>> {
        Box::pin(async move {
            self.inner
                .read(|store| store.projects_snapshot())
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_transcript(
        &self,
        thread_id: ThreadId,
        environment_id: String,
        limit: u64,
    ) -> BoxFuture<'_, Result<crate::ThreadTranscript, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| {
                    store.thread_transcript(thread_id.as_str(), &environment_id, limit)
                })
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_outline(
        &self,
        thread_id: ThreadId,
    ) -> BoxFuture<
        '_,
        Result<Option<conn_contract::ThreadOutline>, EngineError<GetThreadProjectionError>>,
    > {
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_outline(thread_id.as_str()))
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_window(
        &self,
        thread_id: ThreadId,
        entry_id: String,
    ) -> BoxFuture<'_, Result<Option<Value>, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_window(thread_id.as_str(), &entry_id))
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_read(
        &self,
        thread_id: ThreadId,
        query: crate::ThreadReadQuery,
    ) -> BoxFuture<'_, Result<Option<crate::ThreadReadPage>, EngineError<GetThreadProjectionError>>>
    {
        Box::pin(async move {
            self.inner
                .read(move |store| store.thread_read(thread_id.as_str(), &query))
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_history_window(
        &self,
        thread_id: ThreadId,
        anchor: crate::HistoryAnchor,
        view: crate::HistoryView,
    ) -> BoxFuture<'_, Result<crate::ThreadHistory, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| store.history_window(thread_id.as_str(), &anchor, view))
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_history_page(
        &self,
        thread_id: ThreadId,
        cursor: String,
        through_entry_id: Option<String>,
        view: crate::HistoryView,
    ) -> BoxFuture<'_, Result<crate::ThreadHistory, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            let Ok(cursor) = crate::history::decode_cursor(&cursor) else {
                return Ok(crate::ThreadHistory::InvalidCursor);
            };
            self.inner
                .read(move |store| {
                    let high = store.high_water();
                    Ok(store
                        .history_page(
                            thread_id.as_str(),
                            high,
                            &cursor,
                            through_entry_id.as_deref(),
                            view,
                        )?
                        .map_or(crate::ThreadHistory::NotFound, crate::ThreadHistory::Page))
                })
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn thread_snapshot(
        &self,
        thread_id: ThreadId,
    ) -> BoxFuture<'_, Result<Option<Value>, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| {
                    let high = store.high_water();
                    Ok(store.thread_projection(thread_id.as_str())?.map(
                        |projection| json!({"snapshotSequence": high, "projection": projection}),
                    ))
                })
                .await
                .map_err(EngineError::Internal)
        })
    }

    fn bounded_thread_snapshot(
        &self,
        thread_id: ThreadId,
    ) -> BoxFuture<'_, Result<Option<Value>, EngineError<GetThreadProjectionError>>> {
        Box::pin(async move {
            self.inner
                .read(move |store| crate::streams::bounded_snapshot(store, thread_id.as_str()))
                .await
                .map_err(EngineError::Internal)
        })
    }
}

/// The project and provider instance a command would start work on (upstream's
/// `assertDispatchTargetEnabled`), or `None` when it starts none or names no known thread.
fn dispatch_target(
    tx: &Tx<'_>,
    command: &Value,
) -> crate::store::StoreResult<Option<(Option<String>, String)>> {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    // A launch's thread and first message: the run starts in this commit, on the project the
    // command names (the thread does not exist yet).
    if command["type"] == "thread.create" && command["initialMessage"].is_object() {
        let instance = text(&command["initialMessage"]["modelSelection"]["instanceId"])
            .or_else(|| text(&command["modelSelection"]["instanceId"]));
        return Ok(instance.map(|instance| (text(&command["projectId"]), instance)));
    }
    let thread_id = match command["type"].as_str().unwrap_or("") {
        "delegated_task.request" => &command["parentThreadId"],
        "thread.metadata.update" if command.get("continuation").is_none() => return Ok(None),
        "runtime-request.respond"
            if !answers_with_message(tx, command)?
                || matches!(command["decision"].as_str(), Some("decline" | "cancel")) =>
        {
            return Ok(None);
        }
        "message.dispatch"
        | "runtime-request.respond"
        | "thread.metadata.update"
        | "prepared-run.release"
        | "prepared-run.retry" => &command["threadId"],
        _ => return Ok(None),
    };
    let Some(thread_id) = thread_id.as_str() else {
        return Ok(None);
    };
    let Some(thread) = tx.thread(thread_id)? else {
        return Ok(None);
    };
    let project = text(&thread["projectId"]);
    let instance = match command["type"].as_str().unwrap_or("") {
        "message.dispatch" => text(&command["modelSelection"]["instanceId"])
            .or_else(|| text(&thread["modelSelection"]["instanceId"])),
        "delegated_task.request" => text(&command["modelSelection"]["instanceId"]),
        "thread.metadata.update" | "runtime-request.respond" => {
            text(&thread["modelSelection"]["instanceId"])
        }
        _ => match command["runId"].as_str() {
            Some(run_id) => tx
                .entity(thread_id, "runs", run_id)?
                .and_then(|run| text(&run["providerInstanceId"])),
            None => None,
        },
    };
    Ok(instance.map(|instance| (project, instance)))
}

/// Whether a `runtime-request.respond` answers with a user message, which starts a turn.
fn answers_with_message(
    tx: &crate::store::Tx<'_>,
    command: &Value,
) -> crate::store::StoreResult<bool> {
    let (Some(thread_id), Some(request_id)) =
        (command["threadId"].as_str(), command["requestId"].as_str())
    else {
        return Ok(false);
    };
    Ok(tx
        .entity(thread_id, "runtimeRequests", request_id)?
        .is_some_and(|request| request["responseCapability"]["type"] == "message"))
}

#[cfg(test)]
impl Inner {
    pub(crate) fn live_count(&self) -> usize {
        crate::lock(&self.live).len()
    }

    /// Holds the first launch or event pump that reaches `point` until the test resumes it.
    pub(crate) async fn test_pause(&self, point: &'static str) {
        let pause = crate::lock(&self.pauses).remove(point);
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.resume.notified().await;
        }
    }
}

#[cfg(any(test, feature = "fake-provider"))]
impl SqliteEngine {
    /// Test support: writes `fields` into a stored thread row through the event log, as a
    /// record that another server version saved reads (the folder binding refusal tests).
    #[doc(hidden)]
    pub async fn seed_thread_fields(&self, thread_id: &str, fields: Value) -> Result<(), String> {
        let tid = thread_id.to_owned();
        self.inner
            .write(move |tx| {
                let mut row = tx.thread(&tid)?.ok_or("no such thread")?;
                if let (Some(row), Some(fields)) = (row.as_object_mut(), fields.as_object()) {
                    for (key, value) in fields {
                        row.insert(key.clone(), value.clone());
                    }
                }
                tx.append(crate::store::Draft::new(
                    &tid,
                    "thread.metadata-updated",
                    row,
                ))?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
impl SqliteEngine {
    pub(crate) fn inner(&self) -> &Arc<Inner> {
        &self.inner
    }

    /// Holds the next launch or pump that reaches `point`: `launch.receipts-read`,
    /// `launch.before-claim`, `launch.before-projection`, or `pump.event` (an event received,
    /// not stored yet).
    pub(crate) fn test_pause_at(&self, point: &'static str) -> Arc<TestPause> {
        let pause = Arc::new(TestPause::default());
        crate::lock(&self.inner.pauses).insert(point, pause.clone());
        pause
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An error shape the contract rejects becomes an internal error, never a panic.
    #[test]
    fn a_rejected_error_shape_falls_back_to_internal() {
        let built: Result<GetThreadProjectionError, String> = contract_error(
            json!({"_tag": "SomethingElse", "message": "Thread t9 does not exist."}),
        );
        match rejected(built) {
            EngineError::Internal(reason) => assert!(reason.contains("Thread t9"), "{reason}"),
            EngineError::Rejected(_) => panic!("a wrong shape is not a contract error"),
        }
        assert!(matches!(
            rejected(projection_error("t1", "gone")),
            EngineError::Rejected(_)
        ));
    }

    /// A slow read held on the WAL reader pool must not block live streaming commits on the
    /// writer connection.
    #[tokio::test(flavor = "current_thread")]
    async fn slow_wal_read_does_not_block_live_commits() {
        let dir = std::env::temp_dir().join(format!(
            "conn-engine-{}-slow-read-no-block-write",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let engine =
            SqliteEngine::open(EngineConfig::new(dir.join("engine.sqlite"))).expect("open engine");
        let inner = engine.inner().clone();

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let slow_read = tokio::spawn({
            let inner = inner.clone();
            async move {
                inner
                    .read(move |reader| {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        reader.shell_snapshot()
                    })
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("reader entered slow read")
            .expect("entered signal");

        // While the reader is parked inside `ReadPool`, a live commit on the writer succeeds at once.
        let committed = tokio::time::timeout(
            Duration::from_secs(2),
            inner.write(|tx| {
                tx.append(crate::store::Draft::new(
                    "t-live",
                    "thread.created",
                    json!({"id": "t-live", "projectId": "p1", "title": "Live"}),
                ))
            }),
        )
        .await
        .expect("live commit must not wait for slow reader")
        .expect("commit succeeded");
        assert!(committed > 0, "live write committed sequence {committed}");

        let _ = release_tx.send(());
        let snapshot = slow_read
            .await
            .expect("read task")
            .expect("snapshot read succeeded");
        assert!(
            snapshot["threads"]
                .as_array()
                .is_some_and(|rows| !rows.iter().any(|r| r["id"] == "t-live")),
            "pinned WAL read snapshot predates the concurrent commit"
        );
        // A subsequent read sees the newly committed thread.
        let after = engine.shell_snapshot().await.expect("after snapshot");
        assert!(
            after["threads"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|r| r["id"] == "t-live")),
            "subsequent WAL read sees committed thread"
        );

        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod dispatch_error_tests {
    use super::dispatch_error_body;

    #[test]
    fn a_reason_is_message_and_detail_as_upstream_sends_it() {
        let body = dispatch_error_body(
            "c",
            "message.dispatch",
            " Provider instance \"grok\" is disabled for project p. ",
        );
        assert_eq!(
            body["message"],
            "Provider instance \"grok\" is disabled for project p."
        );
        assert_eq!(body["detail"], body["message"]);
    }

    #[test]
    fn a_generic_or_empty_reason_has_no_detail() {
        for reason in [
            "",
            "  ",
            "Failed to dispatch orchestration V2 command: boom",
        ] {
            let body = dispatch_error_body("c", "x", reason);
            assert_eq!(
                body["message"],
                "Failed to dispatch orchestration V2 command"
            );
            assert!(body.get("detail").is_none());
        }
    }
}

/// The attachments `claimed` holds that `before` did not: the copies a claim made. A file the
/// message already kept is not one of them, so a refused command never removes it.
fn new_copies(before: &Value, claimed: &Value) -> Value {
    let kept: Vec<&Value> = before
        .as_array()
        .into_iter()
        .flatten()
        .map(|attachment| &attachment["id"])
        .collect();
    Value::Array(
        claimed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|attachment| !kept.contains(&&attachment["id"]))
            .cloned()
            .collect(),
    )
}

/// `remapComposerContextAttachments`: an inline file chip names the claimed file in place of
/// its upload, matched by position, so the client can pair the chip with its attachment.
fn remap_context(context: &mut Value, before: &Value, after: &Value) {
    let (Some(before), Some(after)) = (before.as_array(), after.as_array()) else {
        return;
    };
    let Some(records) = context.get_mut("records").and_then(Value::as_array_mut) else {
        return;
    };
    for record in records {
        if record["kind"] != "image" && record["kind"] != "file" {
            continue;
        }
        let Some(id) = record.get("attachmentId").and_then(Value::as_str) else {
            continue;
        };
        if let Some(target) = before
            .iter()
            .position(|a| a["id"] == id)
            .and_then(|index| after.get(index))
        {
            record["attachmentId"] = target["id"].clone();
        }
    }
}

/// The copies to release on a refusal, or none when the claim made none.
fn some_copies(copies: Value) -> Option<Value> {
    copies
        .as_array()
        .is_some_and(|c| !c.is_empty())
        .then_some(copies)
}

/// `runtime-request.respond` in `ThreadMessageIntake`: the file count and image budget hold
/// for the whole response before any copy (`validateAttachmentLimits`); then each question's
/// uploads are claimed on their own, so its duplicate check is per question and two
/// questions may share an upload. Each answer gains one line per file with its readable path
/// (`appendUserInputAttachmentPaths`), so the provider's answer protocol stays as it is.
async fn claim_answer_attachments(
    host: &dyn EngineHost,
    thread_id: String,
    mut command: Value,
) -> Result<(Value, Option<Value>), DispatchError> {
    let by_question = command["attachmentsByQuestionId"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let all: Vec<Value> = by_question
        .values()
        .flat_map(|list| list.as_array().cloned().unwrap_or_default())
        .collect();
    host.check_attachment_limits(Value::Array(all))
        .await
        .map_err(DispatchError::Rejected)?;
    let mut answers = command["answers"].as_object().cloned().unwrap_or_default();
    let mut claimed_by_question = serde_json::Map::new();
    let mut copies = Vec::new();
    for (question, attachments) in by_question {
        let prepared = async {
            let claimed = host
                .claim_attachments(thread_id.clone(), attachments.clone())
                .await?;
            if let Value::Array(made) = new_copies(&attachments, &claimed) {
                copies.extend(made);
            }
            let references = host.attachment_references(claimed.clone()).await?;
            Ok::<_, String>((claimed, references))
        }
        .await;
        let (claimed, references) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                host.release_attachments(Value::Array(copies)).await;
                return Err(DispatchError::Rejected(error));
            }
        };
        if !references.is_empty() {
            let answer = answers.remove(&question);
            answers.insert(
                question.clone(),
                with_references(answer, &references.join("\n")),
            );
        }
        claimed_by_question.insert(question, claimed);
    }
    command["attachmentsByQuestionId"] = Value::Object(claimed_by_question);
    command["answers"] = Value::Object(answers);
    Ok((command, some_copies(Value::Array(copies))))
}

/// An answer with `text` after it: one more entry of a list, a new paragraph of a text, or
/// `text` alone for any other answer, a wrapped one too, as upstream makes it.
fn with_references(answer: Option<Value>, text: &str) -> Value {
    match answer {
        Some(Value::Array(mut list)) => {
            list.push(json!(text));
            Value::Array(list)
        }
        Some(Value::String(answer)) if !answer.is_empty() => json!(format!("{answer}\n\n{text}")),
        _ => json!(text),
    }
}
