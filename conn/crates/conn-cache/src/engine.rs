//! The one thread engine both native apps use. Per environment it owns the device rows (through
//! one database task), the kept set, catch-up, and the threads held in memory.
//!
//! - One event path: [`Engine::handle`] reduces a thread held in memory and always queues the
//!   change for the database task.
//! - The database task commits everything queued in one transaction, then moves each thread's
//!   resume cursor ([`Connection::set_thread_cursor`]); a cursor never runs ahead of its rows.
//! - Opening a thread reads its newest window from the device through the same task, after the
//!   writes queued before it, while later stream items wait in a buffer for the window.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use conn_client::Connection;
use conn_contract::{
    OrchestrationV2ThreadHistoryPage, OrchestrationV2ThreadStreamItem as Item, from_json,
};
use conn_state::{ShellState, ThreadActivity, ThreadState, parse_iso8601_epoch_ms};
use serde_json::{Map, Value, json};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use crate::db::{self, Read, Span, ThreadIndex, ThreadWrite, Window};
use crate::rows::{self, Change, OWN};
use crate::turns_db::{TurnBlobCache, TurnCachePage, turns_db_path};

/// How long the database task gathers writes before it commits them, unless a read comes.
const WRITE_WINDOW: std::time::Duration = std::time::Duration::from_millis(200);

/// Read turns the database task serves in a row while reads keep coming, before a queued shell
/// save, vacuum pass and flush get their turn.
const MAX_READ_TURNS: u32 = 4;

/// How often a changed thread list is saved at most. It is megabytes, and only a cache.
const SHELL_SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

/// Default cap on live background kept-set subscriptions (non-open threads). Open threads
/// are always subscribed; older idle threads keep their device rows and catch up via
/// `changesAfterSequence` when opened.
const DEFAULT_MAX_BACKGROUND_SUBSCRIPTIONS: usize = 20;

/// With [`Settings::cover_active`], how long a thread that stopped working or waiting keeps its
/// live stream, so the events that end its turn reach the device after the shell says idle.
const SETTLE_LINGER: std::time::Duration = std::time::Duration::from_secs(10);

/// The longest a stopped thread lingers while its stream is still catching up.
const SETTLE_LINGER_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// With [`Settings::ready_turns`], the most older server pages one fill pass writes for one
/// thread. Each page holds at most 75 rows or 1 MiB, so a pass stays bounded even when a few
/// turns hold hundreds of activities; the next catch-up resumes where it stopped.
const READY_PAGES_PER_PASS: usize = 12;

/// With [`Settings::ready_turns`], how many threads of one environment fill at once.
const READY_FILLS_AT_ONCE: usize = 2;

/// Client-side retention and live-subscription limits.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Threads kept in memory after they close; `None` keeps every kept thread.
    pub threads_in_memory: Option<usize>,
    /// Maximum non-open kept threads subscribed live in the background; `None` disables the cap.
    pub max_background_subscriptions: Option<usize>,
    /// Keeps every thread that is working or waits on the user live in the background, children
    /// included, and applies [`Self::max_background_subscriptions`] to idle threads only. A
    /// thread that stops keeps its stream for [`SETTLE_LINGER`] so its last events land.
    pub cover_active: bool,
    /// Turns each live thread keeps on the device before it is opened: once its stream caught
    /// up, older server pages fill the device in bounded chunks until this many turns are
    /// stored or the thread starts. `None` keeps what the stream's window holds.
    pub ready_turns: Option<usize>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            threads_in_memory: Some(3),
            max_background_subscriptions: Some(DEFAULT_MAX_BACKGROUND_SUBSCRIPTIONS),
            cover_active: false,
            ready_turns: None,
        }
    }
}

/// How many threads an engine streams, for diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// Every live thread stream, open threads included.
    pub subscribed: usize,
    /// Background threads live because they work, wait on the user, or just stopped.
    pub active: usize,
    /// Background idle threads live within the cap.
    pub idle: usize,
    /// Stopped threads still streaming their last events.
    pub lingering: usize,
    /// Streams still catching up.
    pub catching_up: usize,
}

/// Image bytes on the device, by environment, thread and version.
#[derive(Clone, Debug)]
pub struct Images {
    pool: SqlitePool,
    read_pool: SqlitePool,
    env: String,
}

impl Images {
    /// # Errors
    /// Returns the database read error.
    pub async fn get(&self, thread: &str, version: &str) -> Result<Option<Vec<u8>>, sqlx::Error> {
        db::image(&self.read_pool, &self.env, thread, version).await
    }

    /// # Errors
    /// Returns the database write error.
    pub async fn save(&self, thread: &str, version: &str, bytes: &[u8]) -> Result<(), sqlx::Error> {
        db::save_image(&self.pool, &self.env, thread, version, bytes).await
    }

    /// # Errors
    /// Returns the database write error.
    pub async fn forget(&self, thread: &str, version: &str) -> Result<(), sqlx::Error> {
        db::forget_image(&self.pool, &self.env, thread, version).await
    }
}

enum Job {
    Write(String, ThreadWrite),
    /// The thread list to save; the task writes it as `LinkedShellSnapshot` JSON.
    Shell(Box<ShellState>),
    Read {
        thread: String,
        read: Read,
        reply: oneshot::Sender<Option<Window>>,
    },
    /// Resolves after all writes, reads, and shell saves queued before it complete.
    Flush(oneshot::Sender<()>),
    /// How many turns the device holds, counted up to `want`, after the writes before it.
    Depth {
        thread: String,
        want: usize,
        reply: oneshot::Sender<Option<db::Depth>>,
    },
    /// An older page for beneath the tail, written only while the tail still ends at `older`.
    Extend {
        thread: String,
        older: String,
        write: ThreadWrite,
        reply: oneshot::Sender<bool>,
    },
}

struct Held {
    state: ThreadState,
    /// The lowest timeline place in memory; rows below it stay on the device.
    floor: Option<f64>,
    /// Where its first rows came from, for the `sync.open_drawn` line.
    source: &'static str,
}

struct BufferedItem {
    item: Item,
    snapshot_floor: Option<f64>,
    own_row: Option<(String, Option<f64>)>,
}

struct PageRead {
    ticket: u64,
    read: Read,
    sequence: Option<i64>,
    // The device read follows every earlier write. Keep only timeline
    // changes since enqueue, as controls still reduce while reading history.
    updates: Option<Vec<(String, Item)>>,
}

impl PageRead {
    fn observe(&mut self, item: &Item, own_row: Option<&(String, Option<f64>)>) {
        let Some(updates) = &mut self.updates else {
            return;
        };
        let id = if let Some((id, _)) = own_row {
            // A full row supersedes every earlier edit or delta for this id.
            updates.retain(|(previous, _)| previous != id);
            id.as_str()
        } else if let Item::Event2(event) = item
            && (event.event.r#type.ends_with(".delta")
                || event.event.r#type.ends_with(".completed"))
            && let Some(Some(payload)) = &event.event.payload
            && let Some(id) = payload
                .get("id")
                .or_else(|| payload.get("itemId"))
                .and_then(Value::as_str)
        {
            id
        } else {
            return;
        };
        if updates.len() == 3 * db::MAX_ROWS {
            // Never graft a partial replay onto an old tail.
            self.updates = None;
        } else {
            updates.push((id.to_owned(), item.clone()));
        }
    }
}

/// A device or server page. Pass the result to the matching engine completion method.
pub type Pending = oneshot::Receiver<Option<Window>>;

type Committed = std::sync::Arc<std::sync::Mutex<HashMap<String, i64>>>;

/// One environment's threads.
pub struct Engine {
    env: String,
    connection: Connection,
    jobs: mpsc::UnboundedSender<Job>,
    pool: SqlitePool,
    read_pool: SqlitePool,
    outbox_pool: SqlitePool,
    turns_cache: TurnBlobCache,
    settings: Settings,
    index: HashMap<String, ThreadIndex>,
    held: HashMap<String, Held>,
    /// Stream items for threads whose window is being read, applied once it arrives, each
    /// carrying its snapshot floor and own timeline row identity/ordinal for floor filtering.
    loading: HashMap<String, (u64, Vec<BufferedItem>)>,
    open: Vec<String>,
    /// Closed threads still in memory, newest first.
    recent: VecDeque<String>,
    /// Subscribed threads and their catch-up rank.
    subscribed: HashMap<String, u32>,
    /// Active subscription generation per thread: incremented whenever a thread's stream is
    /// started or replaced so stale in-flight items from an older stream cannot mutate state
    /// or clear `resetting`, `stale`, or `catching_up`.
    sub_generation: HashMap<String, u64>,
    next_sub_generation: u64,
    /// The threads the last [`Self::update_kept`] keeps on the device apart from being open;
    /// `None` before the first.
    kept: Option<HashSet<String>>,
    /// The capped subset of [`Self::kept`] that stays live-subscribed in the background
    /// (excluding watch-only sidebar probes); `None` before the first [`Self::update_kept`].
    live_kept: Option<HashSet<String>>,
    /// With [`Settings::cover_active`]: the threads the last [`Self::update_kept`] found working
    /// or waiting on the user.
    active: HashSet<String>,
    /// With [`Settings::cover_active`]: threads that stopped, live until the first instant
    /// (or, while still catching up, the second) so their final events land.
    lingering: HashMap<String, (std::time::Instant, std::time::Instant)>,
    /// Thread IDs the server explicitly refused as missing/deleted; skipped by [`Self::update_kept`]
    /// so shell bursts never re-subscribe them until explicitly opened again.
    missing: HashSet<String>,
    /// Each thread's sequence as the database task last committed it: where a thread that left
    /// its stream resumes.
    committed: Committed,
    /// Threads whose stream sent something this client cannot read: their cursor stays put.
    stale: HashSet<String>,
    /// Threads whose cached timeline is no longer reliable, awaiting a fresh window.
    resetting: HashSet<String>,
    /// Threads (re)subscribed whose `synchronized` has not come yet.
    catching_up: HashSet<String>,
    /// Only the request holding this ticket can complete or clear a page load.
    in_flight: HashMap<String, PageRead>,
    /// The thread list saved on the device, until the app takes it to draw before the server
    /// answers.
    saved_shell: Option<ShellState>,
    shell_saved_at: Option<std::time::Instant>,
    /// The shell sequence last saved: an unchanged list is not written again.
    shell_saved_sequence: Option<Option<i64>>,
    next_generation: u64,
    runtime: tokio::runtime::Handle,
    perf: Perf,
    /// With [`Settings::ready_turns`]: active fill passes by thread, shared with each pass so
    /// revocation can cancel stale work without blocking re-eligibility or reset.
    filling: std::sync::Arc<std::sync::Mutex<FillState>>,
    /// With [`Settings::ready_turns`]: bounds the passes running at once.
    fill_gate: std::sync::Arc<tokio::sync::Semaphore>,
    /// Currently live subagent records per thread in this environment, seeded from SQLite at
    /// [`Self::open`] and reduced synchronously in [`Self::handle_for_subagents`] even when the
    /// parent thread's transcript is not held in memory. Terminal records are removed immediately.
    live_subagents: HashMap<String, HashMap<String, conn_state::SubagentRecord>>,
    /// Background-only parent subscriptions requested by the UI (e.g. cold or active parents of
    /// native Codex subagents), subscribed without opening full transcripts or touching `opened_at`.
    watched_parents: HashSet<String>,
}

/// Bookkeeping for the `sync.open_current` and `sync.kept_current` lines (`conn_client::perf`).
#[derive(Default)]
struct Perf {
    /// Open threads whose `synchronized` waits for their window.
    current_on_load: HashSet<String>,
    synchronized: HashSet<String>,
    kept_ranked: bool,
    kept_logged: bool,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("env", &self.env)
            .field("held", &self.held.len())
            .field("subscribed", &self.subscribed.len())
            .finish_non_exhaustive()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Engine {
    /// Opens the device database at `path` for environment `env` and starts its task on the
    /// current Tokio runtime.
    ///
    /// # Errors
    /// Returns the filesystem or database error.
    pub async fn open(
        path: &Path,
        env: &str,
        connection: Connection,
        settings: Settings,
    ) -> Result<Self, sqlx::Error> {
        let pool = db::open(path).await?;
        let read_pool = db::open_read(path, &pool).await?;
        let outbox_file = crate::outbox::outbox_path(path);
        let legacy = (path != Path::new(db::IN_MEMORY)).then_some(path);
        let outbox_pool = crate::outbox::open_dedicated_pool(&outbox_file, legacy).await?;
        let turns_file = turns_db_path(path);
        let turns_cache = TurnBlobCache::open(&turns_file).await?;
        let index = db::read_index(&read_pool, env).await?;
        let live_subagents = db::read_live_subagents(&read_pool, env).await?;
        let saved_shell = db::read_shell(&read_pool, env)
            .await?
            .and_then(|bytes| saved_shell(&bytes, env));
        let (jobs, rx) = mpsc::unbounded_channel();
        // The cursors on the device are committed: a thread resumes only from one of those.
        let committed: Committed = std::sync::Arc::new(std::sync::Mutex::new(
            index
                .iter()
                .filter_map(|(id, ix)| Some((id.clone(), ix.cursor?)))
                .collect(),
        ));
        tokio::spawn(run(
            pool.clone(),
            read_pool.clone(),
            env.to_owned(),
            connection.clone(),
            rx,
            committed.clone(),
        ));
        Ok(Self {
            env: env.to_owned(),
            connection,
            jobs,
            pool,
            read_pool,
            outbox_pool,
            turns_cache,
            settings,
            index,
            saved_shell,
            shell_saved_at: None,
            shell_saved_sequence: None,
            held: HashMap::new(),
            loading: HashMap::new(),
            open: vec![],
            recent: VecDeque::new(),
            subscribed: HashMap::new(),
            sub_generation: HashMap::new(),
            next_sub_generation: 1,
            kept: None,
            live_kept: None,
            active: HashSet::new(),
            lingering: HashMap::new(),
            missing: HashSet::new(),
            committed,
            stale: HashSet::new(),
            resetting: HashSet::new(),
            catching_up: HashSet::new(),
            in_flight: HashMap::new(),
            next_generation: 1,
            runtime: tokio::runtime::Handle::current(),
            perf: Perf::default(),
            filling: std::sync::Arc::default(),
            fill_gate: std::sync::Arc::new(tokio::sync::Semaphore::new(READY_FILLS_AT_ONCE)),
            live_subagents,
            watched_parents: HashSet::new(),
        })
    }

    /// [`Self::open`] on a database in memory, for when the file cannot be opened: the app
    /// still draws and catches up its threads, and keeps nothing across a relaunch.
    ///
    /// # Errors
    /// Returns the database error.
    pub async fn open_in_memory(
        env: &str,
        connection: Connection,
        settings: Settings,
    ) -> Result<Self, sqlx::Error> {
        Self::open(Path::new(db::IN_MEMORY), env, connection, settings).await
    }

    /// The remote subagents still at work among the device's stored threads, of every
    /// environment (all engines share one database), so a parent whose machine sleeps still
    /// counts (see [`crate::RemoteChildWork`]). Runs on any Tokio runtime.
    pub fn active_remote_children(
        &self,
    ) -> impl std::future::Future<Output = Result<Vec<crate::RemoteChildWork>, sqlx::Error>>
    + Send
    + 'static
    + use<> {
        let pool = self.read_pool.clone();
        async move { db::active_remote_children(&pool).await }
    }

    /// The device outbox of `account` on this environment, stored in its own dedicated
    /// `outbox.sqlite3` database so message sends never contend with thread cache I/O.
    #[must_use]
    pub fn outbox(&self, account: &str) -> crate::Outbox {
        crate::Outbox::with_dedicated_pool(
            self.outbox_pool.clone(),
            crate::OutboxScope::new(account, self.env.clone()),
        )
    }

    /// Dedicated turn-blob SQLite cache (`turns.sqlite`, M2.4) isolated from `outbox.sqlite3`.
    #[must_use]
    pub fn turn_cache(&self) -> &TurnBlobCache {
        &self.turns_cache
    }

    /// Cumulative write transactions performed on `turns.sqlite` (must stay `0` while streaming).
    #[must_use]
    pub fn turn_cache_write_count(&self) -> u64 {
        self.turns_cache.write_count()
    }

    /// Next contiguous upward pagination cursor (`FetchTurns { before_turn_idx }`) for `id`,
    /// when `id` is backed by `turns.sqlite`.
    #[must_use]
    pub fn next_before_turn_idx(&self, id: &str) -> Option<u64> {
        self.held
            .get(id)
            .and_then(|held| held.state.next_before_turn_idx())
    }

    /// Cold-opens `thread_id` directly from `turns.sqlite` (zero JSON parsing, zero SQLite writes)
    /// and materializes its newest `limit` settled turns into memory.
    ///
    /// # Errors
    /// Returns the SQLite or decode error.
    pub async fn open_thread_turns_cold(
        &mut self,
        thread_id: &str,
        limit: u32,
    ) -> Result<Option<TurnCachePage>, sqlx::Error> {
        let page = self
            .turns_cache
            .read_latest(&self.env, thread_id, limit)
            .await?;
        if page.turns.is_empty() {
            return Ok(None);
        }
        let has_more = page.has_more_local || page.has_more_remote;
        let held = self
            .held
            .entry(thread_id.to_owned())
            .or_insert_with(|| Held {
                state: ThreadState::new(thread_id),
                floor: None,
                source: "device",
            });
        held.state
            .apply_turns_cold_open(&page.turns, page.total_turns, has_more);
        self.loading.remove(thread_id);
        if !self.open.iter().any(|open| open == thread_id) {
            self.open.push(thread_id.to_owned());
        }
        Ok(Some(page))
    }

    /// Loads one contiguous older page (`turn_idx < before_turn_idx`) from `turns.sqlite` and
    /// merges it into the held [`ThreadState`]. Returns `missing_remote` in [`TurnCachePage`]
    /// whenever the server needs to supply deeper turns or fill a multi-device hole.
    ///
    /// # Errors
    /// Returns the SQLite or decode error.
    pub async fn load_earlier_turns(
        &mut self,
        thread_id: &str,
        limit: u32,
    ) -> Result<Option<TurnCachePage>, sqlx::Error> {
        let Some(before_turn_idx) = self.next_before_turn_idx(thread_id) else {
            return Ok(None);
        };
        if let Some(held) = self.held.get_mut(thread_id) {
            held.state.loading_earlier = true;
        }
        let page = match self
            .turns_cache
            .read_before(&self.env, thread_id, before_turn_idx, limit)
            .await
        {
            Ok(page) => page,
            Err(err) => {
                if let Some(held) = self.held.get_mut(thread_id) {
                    held.state.loading_earlier = false;
                }
                return Err(err);
            }
        };
        let has_more = page.has_more_local || page.has_more_remote;
        if let Some(held) = self.held.get_mut(thread_id) {
            held.state.prepend_turns_page(&page.turns, has_more);
        }
        Ok(Some(page))
    }

    /// Starts a non-blocking contiguous `turn_idx` upward page read from `turns.sqlite` for UI
    /// callers (GPUI / iOS `conn-ffi`). Pair with [`Self::finish_older_turns`].
    pub fn older_turns_pending(
        &mut self,
        id: &str,
        limit: u32,
    ) -> Option<oneshot::Receiver<Option<TurnCachePage>>> {
        let before_turn_idx = self.next_before_turn_idx(id)?;
        if let Some(held) = self.held.get_mut(id) {
            held.state.loading_earlier = true;
        }
        let cache = self.turns_cache.clone();
        let env = self.env.clone();
        let thread_id = id.to_owned();
        let (tx, rx) = oneshot::channel();
        self.runtime.spawn(async move {
            let page = cache
                .read_before(&env, &thread_id, before_turn_idx, limit)
                .await
                .ok();
            let _ = tx.send(page);
        });
        Some(rx)
    }

    /// Completes a page started with [`Self::older_turns_pending`], returning the number of newly
    /// prepended entries.
    pub fn finish_older_turns(&mut self, id: &str, page: Option<TurnCachePage>) -> usize {
        let Some(held) = self.held.get_mut(id) else {
            return 0;
        };
        match page {
            Some(page) => {
                let has_more = page.has_more_local || page.has_more_remote;
                held.state.prepend_turns_page(&page.turns, has_more)
            }
            None => {
                held.state.loading_earlier = false;
                0
            }
        }
    }

    /// Persists immutable settled turns into `turns.sqlite` (ignoring any `Running` turn so
    /// streaming performs 0 DB writes) and updates the held [`ThreadState`] when open.
    ///
    /// # Errors
    /// Returns the encoding or SQLite error.
    pub async fn record_settled_turns(
        &mut self,
        thread_id: &str,
        turns: &[conn_proto::Turn],
        has_more_older: Option<bool>,
    ) -> Result<usize, sqlx::Error> {
        let written = self
            .turns_cache
            .put_settled_turns(&self.env, thread_id, turns, has_more_older)
            .await?;
        if written > 0
            && let Some(held) = self.held.get_mut(thread_id)
        {
            let highest = held
                .state
                .turn_idx_window()
                .and_then(|window| window.highest_turn_idx);
            let mut newer: Vec<&conn_proto::Turn> = turns
                .iter()
                .filter(|t| {
                    t.status != conn_proto::TurnStatus::Running
                        && highest.is_none_or(|hi| t.turn_idx > hi)
                })
                .collect();
            newer.sort_by_key(|t| t.turn_idx);
            for turn in newer {
                held.state.append_settled_turn(turn);
            }
        }
        Ok(written)
    }

    #[must_use]
    pub fn images(&self) -> Images {
        Images {
            pool: self.pool.clone(),
            read_pool: self.read_pool.clone(),
            env: self.env.clone(),
        }
    }

    #[must_use]
    pub fn environment(&self) -> &str {
        &self.env
    }

    pub fn set_settings(&mut self, settings: Settings) {
        let previous_want = self.settings.ready_turns.filter(|want| *want > 0);
        self.settings = settings;
        let next_want = self.settings.ready_turns.filter(|want| *want > 0);
        if next_want.is_none() {
            self.revoke_all_fills();
        } else if previous_want != next_want {
            self.revoke_all_fills();
            for id in self.subscribed.keys() {
                if self.is_synchronized(id) && self.is_fill_eligible(id) {
                    self.fill(id);
                }
            }
        } else {
            self.revoke_ineligible_fills();
        }
        self.evict();
    }

    /// The thread as the screen draws it, when it is in memory.
    #[must_use]
    pub fn thread(&self, id: &str) -> Option<&ThreadState> {
        self.held.get(id).map(|held| &held.state)
    }

    pub fn thread_mut(&mut self, id: &str) -> Option<&mut ThreadState> {
        self.held.get_mut(id).map(|held| &mut held.state)
    }

    /// Threads in memory.
    pub fn threads(&self) -> impl Iterator<Item = (&String, &ThreadState)> {
        self.held.iter().map(|(id, held)| (id, &held.state))
    }

    /// Where a thread in memory got its first rows: `device` or `server`.
    #[must_use]
    pub fn source(&self, id: &str) -> Option<&'static str> {
        self.held.get(id).map(|held| held.source)
    }

    /// Whether the device holds rows for the thread.
    #[must_use]
    pub fn stored(&self, id: &str) -> bool {
        self.index.get(id).is_some_and(|ix| ix.cursor.is_some())
    }

    #[must_use]
    pub fn is_loading(&self, id: &str) -> bool {
        self.loading.contains_key(id)
    }

    /// Whether `id` currently has an active stream subscription in this engine.
    #[must_use]
    pub fn is_subscribed(&self, id: &str) -> bool {
        self.subscribed.contains_key(id)
    }

    /// Whether `id` has an active stream subscription that has already received `synchronized`.
    #[must_use]
    pub fn is_synchronized(&self, id: &str) -> bool {
        self.subscribed.contains_key(id) && !self.catching_up.contains(id)
    }

    /// Live subagent records of `id` tracked from its stream or seeded from SQLite at open,
    /// whether or not `id`'s full transcript is held in memory.
    pub fn live_subagents(&self, id: &str) -> impl Iterator<Item = &conn_state::SubagentRecord> {
        self.live_subagents
            .get(id)
            .into_iter()
            .flat_map(HashMap::values)
    }

    /// Whether `id` currently has any live subagent record tracked by this engine.
    #[must_use]
    pub fn has_live_subagents(&self, id: &str) -> bool {
        self.live_subagents.contains_key(id)
    }

    /// Whether any thread in this engine currently has a live subagent record.
    #[must_use]
    pub fn has_any_live_subagents(&self) -> bool {
        !self.live_subagents.is_empty()
    }

    /// Live remote subagents tracked synchronously across all threads of this engine (held or
    /// background), without waiting for the async SQLite write window to commit.
    #[must_use]
    pub fn live_remote_children(&self) -> Vec<crate::RemoteChildWork> {
        let mut found = Vec::new();
        for (parent, records) in &self.live_subagents {
            for record in records.values() {
                if record.live()
                    && let Some((environment, thread)) = &record.remote_child
                {
                    found.push(crate::RemoteChildWork {
                        parent_thread_id: parent.clone(),
                        environment_id: environment.clone(),
                        thread_id: thread.clone(),
                    });
                }
            }
        }
        found
    }

    /// Sets the background-only parent streams the UI needs for sidebar agent rows (without
    /// opening full transcripts into memory or marking `opened_at`). Returns whether the set
    /// changed.
    pub fn set_watched_parents(&mut self, parents: HashSet<String>) -> bool {
        if self.watched_parents == parents {
            return false;
        }
        let removed: Vec<String> = self.watched_parents.difference(&parents).cloned().collect();
        self.watched_parents = parents;
        let to_subscribe: Vec<String> = self
            .watched_parents
            .iter()
            .filter(|id| !self.missing.contains(*id) && !self.subscribed.contains_key(*id))
            .cloned()
            .collect();
        for id in to_subscribe {
            let after = if self.resetting.contains(&id) {
                None
            } else {
                self.cursor(&id)
            };
            let generation = self.allocate_sub_generation(&id);
            self.catching_up.insert(id.clone());
            // Rank 1 keeps watched sidebar parents ahead of idle backfill while staying behind
            // the open thread (rank 0).
            self.connection
                .subscribe_thread_from(&id, after, 1, generation);
            self.subscribed.insert(id, 1);
        }
        for id in removed {
            if self.open.iter().any(|open| open == &id)
                || self.live_subagents.contains_key(&id)
                || self
                    .live_kept
                    .as_ref()
                    .is_none_or(|live| live.contains(&id))
            {
                self.revoke_fill_if_ineligible(&id);
                continue;
            }
            if self.is_kept(&id) || self.held.contains_key(&id) {
                self.unsubscribe_only(&id);
            } else {
                self.forget(&id, false);
            }
        }
        true
    }

    fn write(&self, thread: &str, write: ThreadWrite) {
        let _ = self.jobs.send(Job::Write(thread.to_owned(), write));
    }

    fn allocate_sub_generation(&mut self, thread: &str) -> u64 {
        let generation = self.next_sub_generation;
        self.next_sub_generation = self.next_sub_generation.wrapping_add(1).max(1);
        self.sub_generation.insert(thread.to_owned(), generation);
        generation
    }

    /// Whether `generation` matches the active subscription of `thread` (`None` is always
    /// accepted for synthetic/untagged items).
    #[must_use]
    pub fn is_current_generation(&self, thread: &str, generation: Option<u64>) -> bool {
        generation.is_none_or(|expected| self.sub_generation.get(thread).copied() == Some(expected))
    }

    /// The one event path for untagged/synthetic items. Returns whether the thread in memory changed.
    pub fn handle(&mut self, thread: &str, item: Item) -> bool {
        self.handle_for(thread, None, item)
    }

    /// The one event path for stream items carrying their subscription `generation`.
    /// Stale items from a superseded stream are ignored and cannot clear `resetting`, `stale`,
    /// or `catching_up`. Returns whether the thread in memory changed.
    pub fn handle_for(&mut self, thread: &str, generation: Option<u64>, item: Item) -> bool {
        self.handle_for_subagents(thread, generation, item).0
    }

    /// Like [`Self::handle_for`], returning `(held_changed, live_subagents_changed)` so callers
    /// can redraw sidebar agent rows and refresh linked delegate demand synchronously when a
    /// non-held background parent's live subagents change.
    pub fn handle_for_subagents(
        &mut self,
        thread: &str,
        generation: Option<u64>,
        item: Item,
    ) -> (bool, bool) {
        if !self.is_current_generation(thread, generation) {
            return (false, false);
        }
        // Ephemeral live preview frames never touch SQLite, never advance resume cursors,
        // and apply straight into the in-memory `ThreadState` overlay if held.
        if matches!(item, Item::LivePreview(_)) {
            // A replace can arrive while a cold device window is loading. Keep it
            // ahead of its appends, or the whole preview epoch would be lost.
            if let Some((_, buffer)) = self.loading.get_mut(thread) {
                buffer.push(BufferedItem {
                    item,
                    snapshot_floor: None,
                    own_row: None,
                });
                return (false, false);
            }
            let changed = self
                .held
                .get_mut(thread)
                .is_some_and(|held| held.state.apply(item));
            return (changed, false);
        }
        let was_fill_eligible = self.is_fill_eligible(thread);
        let mut live_subagents_changed = self.update_live_subagents(thread, &item);
        let mut write = ThreadWrite::default();
        let mut forget = false;
        let mut snapshot_floor: Option<f64> = None;
        // The thread's own timeline row this event replaces: its id and place.
        let mut own_row: Option<(String, Option<f64>)> = None;
        match &item {
            Item::Synchronized(_) | Item::LivePreview(_) => {}
            Item::Snapshot(snapshot) => {
                let mut projection =
                    serde_json::to_value(&snapshot.projection).unwrap_or(Value::Null);
                write.reset = true;
                write.record = Some(
                    projection
                        .get_mut("thread")
                        .map_or(Value::Null, Value::take),
                );
                for row in rows::snapshot_rows(thread, projection) {
                    snapshot_floor = match (snapshot_floor, row.ord) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    write.put(row);
                }
                write.seq = Some(snapshot.snapshot_sequence);
                write.older = Some(snapshot.history_cursor.clone().flatten());
            }
            Item::Event(event) => {
                let value = serde_json::to_value(&event.event).unwrap_or(Value::Null);
                write.seq = Some(event.sequence);
                match rows::change_of(value) {
                    Change::Row(row) => {
                        if row.kind == "runs" && row.body["status"] == "rolled_back" {
                            self.reset(thread);
                        }
                        if row.kind == OWN {
                            own_row = Some((row.id.clone(), row.ord));
                        }
                        let floor = self.index.get(thread).and_then(|ix| ix.floor);
                        let below = row.kind == OWN
                            && floor.is_some_and(|floor| row.ord.is_some_and(|ord| ord < floor));
                        if below {
                            write.edits.insert(row.id.clone(), row);
                        } else {
                            write.put(row);
                        }
                    }
                    Change::Delete { kind, id } => {
                        write.rows.insert((kind.to_owned(), id), None);
                    }
                    Change::Record(record) => write.record = Some(record),
                    Change::RecordFields(fields) => write.record_fields = Some(fields),
                    Change::ThreadDeleted => forget = true,
                    Change::Nothing => {}
                }
            }
            Item::Event2(event) => write.seq = Some(event.sequence),
        }
        if let Item::Snapshot(_) = &item {
            self.in_flight.remove(thread);
            // A fresh window replaces everything: nothing hidden or unread is left.
            self.resetting.remove(thread);
            self.stale.remove(thread);
            self.revoke_fill(thread);
        }
        if forget {
            live_subagents_changed |= self.live_subagents.remove(thread).is_some();
            self.forget(thread, true);
        } else if !matches!(item, Item::Synchronized(_)) {
            if self.stale.contains(thread) {
                write.seq = None;
            }
            let entry = self.index.entry(thread.to_owned()).or_default();
            if let Some(record) = &write.record {
                entry.record = Some(record.clone());
            }
            if write.reset {
                entry.cursor = write.seq;
                entry.floor = snapshot_floor;
            } else if entry.floor.is_none() {
                entry.floor = write
                    .rows
                    .values()
                    .flatten()
                    .filter_map(|row| row.ord)
                    .reduce(f64::min);
            }
            self.write(thread, write);
        }
        let synchronized = matches!(item, Item::Synchronized(_));
        let caught_up = synchronized && self.catching_up.remove(thread);
        if synchronized {
            self.fill(thread);
        } else if live_subagents_changed {
            let now_fill_eligible = self.is_fill_eligible(thread);
            if !was_fill_eligible && now_fill_eligible {
                self.fill(thread);
            } else if was_fill_eligible && !now_fill_eligible {
                self.revoke_fill(thread);
            }
        }
        if synchronized && conn_client::perf::enabled() {
            self.note_synchronized(thread, caught_up);
        }
        if let Some((_, buffer)) = self.loading.get_mut(thread) {
            if matches!(item, Item::Snapshot(_)) {
                buffer.clear();
            }
            buffer.push(BufferedItem {
                item,
                snapshot_floor,
                own_row,
            });
            return (false, live_subagents_changed);
        }
        if let Some(page) = self.in_flight.get_mut(thread) {
            page.observe(&item, own_row.as_ref());
        }
        let Some(held) = self.held.get_mut(thread) else {
            return (false, live_subagents_changed);
        };
        if matches!(item, Item::Snapshot(_)) {
            held.floor = snapshot_floor;
        }
        // An update of a row below the window stays on the device; drawing it at the end
        // would put an old row under the newest.
        if let Some(floor) = held.floor
            && let Some((id, ord)) = &own_row
            && ord.is_some_and(|ord| ord < floor)
            && !held.state.entries.iter().any(|entry| entry.id() == id)
        {
            return (false, live_subagents_changed);
        }
        let changed = held.state.apply(item);
        if self.perf.current_on_load.remove(thread) {
            conn_client::perf::open_current(thread);
        }
        (changed, live_subagents_changed)
    }

    fn update_live_subagents(&mut self, thread: &str, item: &Item) -> bool {
        use conn_contract::{
            OrchestrationV2DomainEvent as DomainEvent, OrchestrationV2RunStatus as RunStatus,
            OrchestrationV2Subagent,
        };

        match item {
            Item::Synchronized(_) | Item::LivePreview(_) => false,
            Item::Snapshot(snapshot) => {
                let rolled_back: HashSet<&str> = snapshot
                    .projection
                    .runs
                    .iter()
                    .filter(|run| run.status == RunStatus::RolledBack)
                    .map(|run| run.id.as_str())
                    .collect();
                let mut next = HashMap::new();
                for sub in &snapshot.projection.subagents {
                    if sub
                        .run_id
                        .as_deref()
                        .is_some_and(|run_id| rolled_back.contains(run_id))
                    {
                        continue;
                    }
                    let record = conn_state::SubagentRecord::from_subagent(sub);
                    if record.live() {
                        next.insert(record.id.clone(), record);
                    }
                }
                if next.is_empty() {
                    self.live_subagents.remove(thread).is_some()
                } else if self.live_subagents.get(thread) == Some(&next) {
                    false
                } else {
                    self.live_subagents.insert(thread.to_owned(), next);
                    true
                }
            }
            Item::Event(event) => match &event.event {
                DomainEvent::SubagentUpdated(ev) => {
                    let record = conn_state::SubagentRecord::from_subagent(&ev.payload);
                    self.apply_live_subagent_record(thread, record)
                }
                DomainEvent::RunUpdated(ev) if ev.payload.status == RunStatus::RolledBack => {
                    let Some(map) = self.live_subagents.get_mut(thread) else {
                        return false;
                    };
                    let before = map.len();
                    map.retain(|_, record| {
                        record.run_id.as_deref() != Some(ev.payload.id.as_str())
                    });
                    let changed = map.len() != before;
                    if map.is_empty() {
                        self.live_subagents.remove(thread);
                    }
                    changed
                }
                _ => false,
            },
            Item::Event2(event) if event.event.r#type == "subagent.updated" => {
                let Some(Some(payload)) = &event.event.payload else {
                    return false;
                };
                let Ok(sub) = from_json::<OrchestrationV2Subagent>(payload.clone()) else {
                    return false;
                };
                let record = conn_state::SubagentRecord::from_subagent(&sub);
                self.apply_live_subagent_record(thread, record)
            }
            Item::Event2(_) => false,
        }
    }

    fn apply_live_subagent_record(
        &mut self,
        thread: &str,
        record: conn_state::SubagentRecord,
    ) -> bool {
        if record.live() {
            let map = self.live_subagents.entry(thread.to_owned()).or_default();
            if map.get(&record.id) == Some(&record) {
                return false;
            }
            map.insert(record.id.clone(), record);
            true
        } else if let Some(map) = self.live_subagents.get_mut(thread) {
            let removed = map.remove(&record.id).is_some();
            if map.is_empty() {
                self.live_subagents.remove(thread);
            }
            removed
        } else {
            false
        }
    }

    /// Notes a thread's `synchronized` for the `sync.*` lines. An open thread whose catch-up it
    /// ends is current once the item is applied: now, or when its window arrives.
    fn note_synchronized(&mut self, thread: &str, ended_catch_up: bool) {
        if !self.subscribed.contains_key(thread) {
            return;
        }
        self.perf.synchronized.insert(thread.to_owned());
        if ended_catch_up && self.open.iter().any(|open| open == thread) {
            self.perf.current_on_load.insert(thread.to_owned());
        }
        self.check_kept_current();
    }

    fn check_kept_current(&mut self) {
        let perf = &mut self.perf;
        if perf.kept_ranked
            && !perf.kept_logged
            && !self.subscribed.is_empty()
            && self
                .subscribed
                .keys()
                .all(|id| perf.synchronized.contains(id))
        {
            perf.kept_logged = true;
            conn_client::perf::kept_current(self.subscribed.len());
        }
    }

    /// Whether `thread` is eligible for automatic [`Settings::ready_turns`] history backfill.
    /// Open threads, threads with live subagents, and threads in the ordinary background live
    /// set (`live_kept`: working/attention, finishing linger, and the capped idle set) are
    /// eligible. Watch-only sidebar probes (`watched_parents` alone) are not.
    fn is_fill_eligible(&self, thread: &str) -> bool {
        self.open.iter().any(|open| open == thread)
            || self.live_subagents.contains_key(thread)
            || self
                .live_kept
                .as_ref()
                .is_some_and(|live| live.contains(thread))
    }

    fn revoke_fill(&self, thread: &str) {
        self.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revoke(thread);
    }

    fn revoke_all_fills(&self) {
        self.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revoke_all();
    }

    fn revoke_fill_if_ineligible(&self, thread: &str) {
        if !self.is_synchronized(thread)
            || !self.is_fill_eligible(thread)
            || self.stale.contains(thread)
            || self.resetting.contains(thread)
        {
            self.revoke_fill(thread);
        }
    }

    fn revoke_ineligible_fills(&self) {
        self.filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain_eligible(|id| {
                self.is_synchronized(id)
                    && self.is_fill_eligible(id)
                    && !self.stale.contains(id)
                    && !self.resetting.contains(id)
            });
    }

    /// With [`Settings::ready_turns`]: once a live thread's stream caught up, writes older
    /// server pages beneath its device rows until they hold the turns asked for, the thread
    /// starts, or the pass spent [`READY_PAGES_PER_PASS`]. Pages go to the device only; the
    /// thread in memory takes them as it pages back. A failed read ends the pass quietly, and
    /// the next catch-up (a reconnect, a fresh window) tries again, so nothing loops offline.
    fn fill(&self, thread: &str) {
        let Some(want) = self.settings.ready_turns.filter(|want| *want > 0) else {
            return;
        };
        if !self.is_synchronized(thread)
            || !self.is_fill_eligible(thread)
            || self.stale.contains(thread)
            || self.resetting.contains(thread)
        {
            return;
        }
        let (cancel, cancelled) = oneshot::channel();
        let token = {
            let mut filling = self
                .filling
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if filling.active.contains_key(thread) {
                return;
            }
            filling.next_token = filling.next_token.wrapping_add(1).max(1);
            let token = filling.next_token;
            filling
                .active
                .insert(thread.to_owned(), FillEntry { token, cancel });
            token
        };
        let pass = Fill {
            guard: FillGuard {
                thread: thread.to_owned(),
                token,
                filling: self.filling.clone(),
            },
            want,
            jobs: self.jobs.clone(),
            connection: self.connection.clone(),
            gate: self.fill_gate.clone(),
            cancelled,
        };
        self.runtime.spawn(pass.run());
    }

    /// After a rollback or a gap we cannot bridge, keep the cursor where it
    /// is and request a fresh window from the subscription.
    fn reset(&mut self, thread: &str) {
        self.cancel_page(thread);
        self.revoke_fill(thread);
        self.stale.insert(thread.to_owned());
        if !self.resetting.insert(thread.to_owned()) {
            return;
        }
        let rank = self.subscribed.get(thread).copied().unwrap_or(0);
        let generation = self.allocate_sub_generation(thread);
        self.connection.unsubscribe_thread(thread);
        self.connection
            .subscribe_thread_from(thread, None, rank, generation);
        self.subscribed.insert(thread.to_owned(), rank);
        self.catching_up.insert(thread.to_owned());
    }

    fn resume_cursor(&self, id: &str) -> Option<i64> {
        if self.resetting.contains(id) {
            None
        } else {
            self.cursor(id)
        }
    }

    /// The preview option is negotiated on the wire. Replace the request when
    /// crossing rank zero, without invalidating an already synchronized window.
    fn subscribe_at_rank(&mut self, id: &str, rank: u32) {
        if self.subscribed.insert(id.to_owned(), rank).is_none() {
            self.catching_up.insert(id.to_owned());
        }
        let generation = self.allocate_sub_generation(id);
        self.connection
            .subscribe_thread_from(id, self.resume_cursor(id), rank, generation);
    }

    /// Subscribes a kept thread again after its stream ended, at its rank and committed cursor.
    /// False when the engine does not keep the thread.
    pub fn resubscribe(&mut self, id: &str) -> bool {
        let Some(rank) = self.subscribed.get(id).copied() else {
            return false;
        };
        self.revoke_fill(id);
        let after = self.resume_cursor(id);
        let generation = self.allocate_sub_generation(id);
        self.connection
            .subscribe_thread_from(id, after, rank, generation);
        self.catching_up.insert(id.to_owned());
        true
    }

    /// Requests a fresh authoritative snapshot for `id` without changing which threads the
    /// engine keeps. Returns `false` when `id` is not currently subscribed.
    pub fn refresh_thread(&mut self, id: &str) -> bool {
        if !self.subscribed.contains_key(id) {
            return false;
        }
        self.reset(id);
        true
    }

    /// The stream sent an item this client cannot read: keep the thread's cursor where it is.
    pub fn mark_stale(&mut self, thread: &str) {
        self.mark_stale_for(thread, None);
    }

    /// Like [`Self::mark_stale`], ignoring stale notifications from a superseded stream.
    pub fn mark_stale_for(&mut self, thread: &str, generation: Option<u64>) {
        if self.is_current_generation(thread, generation) {
            self.stale.insert(thread.to_owned());
            self.revoke_fill(thread);
        }
    }

    /// Opens a thread. `None` when it is in memory already; otherwise its window is on its
    /// way from the device: pass it to [`Self::finish_open`].
    pub fn open_thread(&mut self, id: &str) -> Option<Pending> {
        let was_fill_eligible = self.is_fill_eligible(id);
        self.missing.remove(id);
        if !self.open.iter().any(|open| open == id) {
            self.open.push(id.to_owned());
        }
        self.recent.retain(|recent| recent != id);
        self.write(
            id,
            ThreadWrite {
                opened_at: Some(now_ms()),
                ..ThreadWrite::default()
            },
        );
        if let Some(ix) = self.index.get_mut(id) {
            ix.opened_at = now_ms();
        }
        if self.subscribed.get(id) != Some(&0) {
            self.subscribe_at_rank(id, 0);
        }
        if !was_fill_eligible && self.is_synchronized(id) {
            self.fill(id);
        }
        // A thread already current opens current: the line goes out once it is in memory.
        let current = conn_client::perf::enabled()
            && self.perf.synchronized.contains(id)
            && !self.catching_up.contains(id);
        if self.held.contains_key(id) && !self.loading.contains_key(id) {
            if current {
                conn_client::perf::open_current(id);
            }
            return None;
        }
        if current {
            self.perf.current_on_load.insert(id.to_owned());
        }
        if self.loading.contains_key(id) {
            return None;
        }
        let ticket = self.next_generation;
        self.next_generation += 1;
        self.loading.insert(id.to_owned(), (ticket, vec![]));
        let device = self.read(id, None);
        let (reply, rx) = oneshot::channel();
        self.runtime.spawn(async move {
            let window = device.await.ok().flatten().map(|mut w| {
                w.request = ticket;
                w
            });
            let _ = reply.send(window);
        });
        Some(rx)
    }

    fn read(&self, id: &str, before: Option<f64>) -> Pending {
        self.read_page(id, before.map_or(Read::Open, Read::Before))
    }

    fn read_page(&self, id: &str, read: Read) -> Pending {
        let (reply, rx) = oneshot::channel();
        let _ = self.jobs.send(Job::Read {
            thread: id.to_owned(),
            read,
            reply,
        });
        rx
    }

    /// The window [`Self::open_thread`] asked for. A thread the device does not hold yet waits
    /// for its first snapshot. Returns whether the thread is now in memory.
    pub fn finish_open(&mut self, id: &str, window: Option<Window>) -> bool {
        if let Some(window) = &window
            && self
                .loading
                .get(id)
                .is_some_and(|(ticket, _)| window.request != *ticket)
        {
            return false;
        }
        let Some((_, buffer)) = self.loading.remove(id) else {
            return self.held.contains_key(id);
        };
        let mut held = match window {
            Some(window) => held_from(id, window),
            None => Held {
                state: ThreadState::new(id),
                floor: None,
                source: "server",
            },
        };

        for buffered in buffer {
            if matches!(buffered.item, Item::Snapshot(_)) {
                held.floor = buffered.snapshot_floor;
            }
            // An update of a row below the window stays on the device; drawing it at the end
            // would put an old row under the newest.
            if let Some(floor) = held.floor
                && let Some((row_id, ord)) = &buffered.own_row
                && ord.is_some_and(|ord| ord < floor)
                && !held.state.entries.iter().any(|entry| entry.id() == row_id)
            {
                continue;
            }
            held.state.apply(buffered.item);
        }
        // A kept thread whose stream already caught up in the background gets no second marker:
        // its window from the device is current.
        if self.subscribed.contains_key(id) && !self.catching_up.contains(id) {
            held.state.synchronized = true;
        }
        // Keep the lightweight live-subagent index in step with what the opened window holds.
        let live: HashMap<String, conn_state::SubagentRecord> = held
            .state
            .current_subagents()
            .filter(|record| record.live())
            .map(|record| (record.id.clone(), record.clone()))
            .collect();
        if live.is_empty() {
            self.live_subagents.remove(id);
        } else {
            self.live_subagents.insert(id.to_owned(), live);
        }
        self.held.insert(id.to_owned(), held);
        if self.perf.current_on_load.remove(id) {
            conn_client::perf::open_current(id);
        }
        true
    }

    /// Closes a thread. It stays in memory among the last few closed, then leaves. A thread
    /// outside the live background set leaves its stream now; a thread outside the kept set
    /// also drops its device rows once it leaves memory.
    pub fn close_thread(&mut self, id: &str) {
        self.cancel_page(id);
        self.open.retain(|open| open != id);
        if (!self.settings.cover_active && self.settings.max_background_subscriptions == Some(0))
            || !self.is_live_kept(id)
                && !self.watched_parents.contains(id)
                && !self.live_subagents.contains_key(id)
        {
            self.unsubscribe_only(id);
            if !self.is_kept(id) && !self.held.contains_key(id) {
                self.forget(id, false);
            }
        } else {
            if self.subscribed.get(id) == Some(&0) {
                self.subscribe_at_rank(id, 1);
            }
            self.revoke_fill_if_ineligible(id);
        }
        if self.held.contains_key(id) {
            self.recent.retain(|recent| recent != id);
            self.recent.push_front(id.to_owned());
        }
        self.loading.remove(id);
        self.evict();
    }

    fn unsubscribe_only(&mut self, id: &str) {
        self.revoke_fill(id);
        if self.subscribed.remove(id).is_some() {
            self.sub_generation.remove(id);
            self.catching_up.remove(id);
            self.resetting.remove(id);
            self.stale.remove(id);
            self.perf.current_on_load.remove(id);
            self.perf.synchronized.remove(id);
            self.connection.unsubscribe_thread(id);
        }
    }

    fn evict(&mut self) {
        let Some(limit) = self.settings.threads_in_memory else {
            return;
        };
        while self.recent.len() > limit {
            if let Some(id) = self.recent.pop_back() {
                self.held.remove(&id);
                if !self.is_kept(&id) && !self.subscribed.contains_key(&id) {
                    self.forget(&id, false);
                }
            }
        }
    }

    /// Where `id`'s stream resumes: the sequence its rows were last committed at. A thread
    /// with no committed window, or one the device dropped, starts cold.
    fn cursor(&self, id: &str) -> Option<i64> {
        self.index.get(id)?;
        self.committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .copied()
    }

    /// Whether the kept set holds `id` on disk; every thread is kept until the first
    /// [`Self::update_kept`].
    fn is_kept(&self, id: &str) -> bool {
        self.kept.as_ref().is_none_or(|kept| kept.contains(id))
    }

    /// Whether `id` stays live-subscribed in the background; every thread is live-kept until
    /// the first [`Self::update_kept`].
    fn is_live_kept(&self, id: &str) -> bool {
        self.live_kept.as_ref().is_none_or(|live| live.contains(id))
    }

    /// Pins a visible timeline row during live updates. Clear when following the tail.
    pub fn set_history_anchor(&mut self, id: &str, item_id: Option<&str>) {
        if let Some(held) = self.held.get_mut(id) {
            held.state.set_history_anchor(item_id);
        }
    }

    /// Requests one older page from the device, then the server on a miss.
    ///
    /// When the thread is backed by `turns.sqlite` ([`conn_state::ThreadState::turn_idx_window`]),
    /// uses contiguous `turn_idx` pagination (`Read::TurnsBefore(before_turn_idx)`) with zero JSON
    /// parsing instead of opaque sequence cursors.
    pub fn older(&mut self, id: &str) -> Option<Pending> {
        let held = self.held.get(id)?;
        if !held.state.has_more_history {
            return None;
        }
        if let Some(before_turn_idx) = held.state.next_before_turn_idx() {
            return self.start_turn_page(id, before_turn_idx, crate::DEFAULT_TURN_PAGE_LIMIT);
        }
        let read = held.state.older_item_id().map_or_else(
            || Read::Before(held.floor.unwrap_or(f64::MAX)),
            |edge| Read::Older(edge.to_owned()),
        );
        self.start_page(id, read)
    }

    /// Starts an async contiguous `turn_idx` upward page read from `turns.sqlite`, returning a
    /// standard [`Pending`] receiver compatible with GPUI and iOS `conn-ffi` `finish_older`.
    fn start_turn_page(&mut self, id: &str, before_turn_idx: u64, limit: u32) -> Option<Pending> {
        if self.in_flight.contains_key(id) || self.resetting.contains(id) {
            return None;
        }
        let held = self.held.get_mut(id)?;
        held.state.loading_earlier = true;
        held.state.loading_newer = false;
        let ticket = self.next_generation;
        self.next_generation += 1;
        let read = Read::TurnsBefore(before_turn_idx);
        self.in_flight.insert(
            id.to_owned(),
            PageRead {
                ticket,
                read,
                sequence: held.state.sequence,
                updates: Some(Vec::new()),
            },
        );
        let cache = self.turns_cache.clone();
        let env = self.env.clone();
        let thread = id.to_owned();
        let (reply, rx) = oneshot::channel();
        self.runtime.spawn(async move {
            let window = match cache
                .read_before(&env, &thread, before_turn_idx, limit)
                .await
            {
                Ok(turn_page) => Some(Window {
                    request: ticket,
                    turn_page: Some(turn_page),
                    ..Default::default()
                }),
                Err(_) => None,
            };
            let _ = reply.send(window);
        });
        Some(rx)
    }

    /// Requests one page exclusively after the current window.
    pub fn newer(&mut self, id: &str) -> Option<Pending> {
        let state = self.thread(id)?;
        if !state.has_newer_history {
            return None;
        }
        self.start_page(id, Read::Newer(state.newer_item_id()?.to_owned()))
    }

    /// Requests a window containing a visible item, without walking intervening pages.
    pub fn seek(&mut self, id: &str, item_id: &str) -> Option<Pending> {
        self.start_page(id, Read::Around(item_id.to_owned()))
    }

    /// Returns to the bounded live tail, including changes while reading history.
    pub fn latest(&mut self, id: &str) -> Option<Pending> {
        self.start_page(id, Read::Latest)
    }

    fn start_page(&mut self, id: &str, read: Read) -> Option<Pending> {
        if self.in_flight.contains_key(id) || self.resetting.contains(id) {
            return None;
        }
        let held = self.held.get_mut(id)?;
        held.state.loading_earlier = !matches!(read, Read::Newer(_));
        held.state.loading_newer = !matches!(read, Read::Older(_) | Read::Before(_));
        let cursor = held.state.history_cursor.clone();
        let ticket = self.next_generation;
        self.next_generation += 1;
        self.in_flight.insert(
            id.to_owned(),
            PageRead {
                ticket,
                read: read.clone(),
                sequence: held.state.sequence,
                updates: Some(Vec::new()),
            },
        );
        let device = self.read_page(id, read.clone());
        let (reply, rx) = oneshot::channel();
        let (connection, thread, jobs) =
            (self.connection.clone(), id.to_owned(), self.jobs.clone());
        let (pool, env) = (self.pool.clone(), self.env.clone());
        self.runtime.spawn(async move {
            let device = device.await.ok().flatten();
            let window =
                match load_page(&connection, &pool, &env, &thread, &read, device, cursor).await {
                    Ok(window) => window,
                    Err(error)
                        if conn_client::is_invalid_history_cursor(&error)
                            && !matches!(read, Read::Older(_) | Read::Before(_)) =>
                    {
                        let (reply, rx) = oneshot::channel();
                        let _ = jobs.send(Job::Read {
                            thread,
                            read: Read::Latest,
                            reply,
                        });
                        rx.await.ok().flatten()
                    }
                    Err(_) => None,
                };
            let _ = reply.send(Some(tagged(window, ticket)));
        });
        Some(rx)
    }

    fn cancel_page(&mut self, id: &str) -> Option<PageRead> {
        if let Some(held) = self.held.get_mut(id) {
            held.state.loading_earlier = false;
            held.state.loading_newer = false;
        }
        self.in_flight.remove(id)
    }

    /// Applies a matching older reply. A failed read is retryable at the same edge.
    pub fn finish_older(&mut self, id: &str, window: Option<Window>) -> usize {
        self.finish_page(id, window, |r| {
            matches!(r, Read::Older(_) | Read::Before(_) | Read::TurnsBefore(_))
        })
        .unwrap_or(0)
    }

    /// Applies a matching newer reply, returning the number of rows advanced.
    pub fn finish_newer(&mut self, id: &str, window: Option<Window>) -> usize {
        self.finish_page(id, window, |r| matches!(r, Read::Newer(_)))
            .unwrap_or(0)
    }

    /// Completes a seek or return to latest. Invalid anchors fall back to the
    /// cached tail. Transport failures preserve the previous window for retry.
    pub fn finish_seek(&mut self, id: &str, window: Option<Window>) -> bool {
        self.finish_page(id, window, |r| matches!(r, Read::Around(_) | Read::Latest))
            .is_some()
    }

    fn finish_page(
        &mut self,
        id: &str,
        window: Option<Window>,
        accepts: impl FnOnce(&Read) -> bool,
    ) -> Option<usize> {
        let flight = self.in_flight.get(id)?;
        if !accepts(&flight.read) || window.as_ref().is_some_and(|w| w.request != flight.ticket) {
            return None;
        }
        let PageRead {
            read,
            sequence,
            updates,
            ..
        } = self.cancel_page(id)?;
        // Fast path (M2.4): contiguous `turn_idx` page decoded straight from `turns.sqlite`
        // with zero JSON parsing.
        if let Read::TurnsBefore(before) = read {
            let turn_page = window.and_then(|w| w.turn_page)?;
            let held = self.held.get_mut(id)?;
            if held.state.next_before_turn_idx() != Some(before) {
                return None;
            }
            let has_more = turn_page.has_more_local || turn_page.has_more_remote;
            let added = held.state.prepend_turns_page(&turn_page.turns, has_more);
            held.floor = None;
            return Some(added);
        }
        let mut window = window.filter(|w| w.page.is_some() || !w.record.is_null())?;
        let latest = window.latest;
        let incomplete = window.incomplete;
        let server = window.page.is_some();
        let store = window.store.take();
        let (page, controls) = history_page(id, window).ok()?;
        let held = self.held.get_mut(id)?;
        if !latest
            && match &read {
                Read::Older(edge) => held.state.older_item_id() != Some(edge.as_str()),
                Read::Newer(edge) => held.state.newer_item_id() != Some(edge.as_str()),
                _ => false,
            }
        {
            return None;
        }
        let extends_tail = latest || !matches!(read, Read::Older(_) | Read::Before(_));
        let snapshot = page.snapshot_sequence;
        // A device cursor is a resume token. It can be frozen even while
        // new rows commit. Only an HTTP reply can predate the request.
        if extends_tail
            && page.has_newer != Some(true)
            && (incomplete
                || updates.is_none()
                || (server && sequence.is_some_and(|seq| seq > snapshot)))
        {
            self.reset(id);
            return None;
        }
        if let Some(write) = store {
            let _ = self.jobs.send(Job::Write(id.to_owned(), write));
        }
        held.state.restore_history_controls(
            &controls.runs,
            &controls.checkpoints,
            &controls.messages,
        );
        let mut updates = updates.unwrap_or_default();
        if !latest && matches!(read, Read::Newer(_)) && !updates.is_empty() {
            // The retained half of an append has already reduced these
            // edits. Reapplying a text delta there would duplicate it.
            let drawn: HashSet<_> = held.state.entries.iter().map(|entry| entry.id()).collect();
            updates.retain(|(id, _)| !drawn.contains(id.as_str()));
        }
        let wire_count = page.items.len();
        let added = match read {
            Read::Older(_) | Read::Before(_) if !latest => held.state.prepend_history_page(page),
            Read::Newer(_) if !latest => held.state.append_history_page(page),
            _ => held.state.replace_history_page(page),
        };
        // A page with a gap still filters tail inserts via outside_window.
        // On reaching the end, replay before accepting more live events.
        if extends_tail {
            for (_, update) in updates {
                let seq = match &update {
                    Item::Event(event) => event.sequence,
                    Item::Event2(event) => event.sequence,
                    _ => continue,
                };
                if !server || seq > snapshot {
                    held.state.apply(update);
                }
            }
        }
        // After navigation the reducer filters edits by the ordinals of its
        // retained entries. The old snapshot floor may now be above them.
        held.floor = None;
        // A page made entirely of filtered wire rows still advances the
        // edge. Consumers distinguish progress from a retryable failure.
        Some(if added == 0 { wire_count } else { added })
    }

    /// The thread list saved on the device at the last launch, to draw at once (not
    /// synchronized). `None` after the first call or when none is saved.
    pub fn take_saved_shell(&mut self) -> Option<ShellState> {
        self.saved_shell.take()
    }

    /// Whether a thread list at `sequence` should be saved now: always when `now` (going to
    /// the background or quitting), else only when it changed and the last save is
    /// [`SHELL_SAVE_EVERY`] old. The list is a cache; the server's shell replaces it.
    #[must_use]
    pub fn shell_save_due(&self, sequence: Option<i64>, now: bool) -> bool {
        now || (self.shell_saved_sequence != Some(sequence)
            && self
                .shell_saved_at
                .is_none_or(|at| at.elapsed() >= SHELL_SAVE_EVERY))
    }

    /// Saves a synchronized thread list for the next launch. The database task serializes and
    /// writes it, off the caller's thread. Ask [`Self::shell_save_due`] first.
    pub fn save_shell(&mut self, shell: ShellState) {
        self.shell_saved_at = Some(std::time::Instant::now());
        self.shell_saved_sequence = Some(shell.sequence);
        let _ = self.jobs.send(Job::Shell(Box::new(shell)));
    }

    /// Resolves once everything queued before this call is written, for a quit that must not
    /// lose the last save.
    pub fn flush(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let (reply, rx) = oneshot::channel();
        let _ = self.jobs.send(Job::Flush(reply));
        async move {
            let _ = rx.await;
        }
    }

    /// Keeps the device in step with the shell: every unsettled thread keeps its device rows,
    /// open threads stay subscribed at rank 0, and up to [`Settings::max_background_subscriptions`]
    /// non-open kept threads stay live-subscribed (attention first, then working, then most
    /// recently updated). Older idle threads beyond the cap leave their live streams while
    /// keeping their device rows so opening one catches up via `changesAfterSequence`.
    /// With [`Settings::cover_active`] the cap counts idle threads only: every thread that works
    /// or waits on the user stays live, children included, and one that stops lingers until
    /// [`Self::kept_due`], when this should run again.
    /// Call it with a synchronized shell only: a thread missing from a shell is judged by its
    /// stored record, never by its absence.
    pub fn update_kept(&mut self, shell: &ShellState) {
        self.update_kept_where(shell, |_| true);
    }

    /// [`Self::update_kept`] on the threads of `shell` that `own` accepts: a merged list judged
    /// for one environment without copying it.
    pub fn update_kept_where(&mut self, shell: &ShellState, own: impl Fn(&str) -> bool) {
        let previously_eligible: HashSet<String> = self
            .subscribed
            .keys()
            .filter(|id| self.is_fill_eligible(id))
            .cloned()
            .collect();
        let mut want: HashMap<String, (u8, i64)> = HashMap::new();
        for thread in shell.top_level_active_threads().filter(|t| own(&t.id)) {
            if self.missing.contains(&thread.id) {
                continue;
            }
            let tier = match shell.activity(&thread.id) {
                ThreadActivity::NeedsAttention => 1,
                ThreadActivity::Working => 2,
                ThreadActivity::Idle | ThreadActivity::Failed => 3,
            };
            let updated = parse_iso8601_epoch_ms(&thread.updated_at).unwrap_or(0);
            want.insert(thread.id.clone(), (tier, updated));
        }
        for (id, ix) in &self.index {
            if self.missing.contains(id) {
                continue;
            }
            let shown = shell.find_thread(id).filter(|_| own(id));
            if shown.is_some_and(|t| t.deleted_at.is_some()) {
                continue;
            }
            let unsettled_record = shown.is_none()
                && ix
                    .record
                    .as_ref()
                    .is_some_and(|r| r["settledAt"].is_null() && r["archivedAt"].is_null());
            if unsettled_record {
                want.entry(id.clone())
                    .or_insert((3, ix.active_at.max(ix.opened_at)));
            }
        }
        if self.settings.cover_active {
            self.want_active(shell, &own, &mut want);
        }
        for id in self.live_subagents.keys() {
            if self.missing.contains(id) {
                continue;
            }
            let Some(thread) = shell
                .find_thread(id)
                .filter(|t| t.deleted_at.is_none() && own(&t.id))
            else {
                continue;
            };
            let updated = parse_iso8601_epoch_ms(&thread.updated_at).unwrap_or(0);
            want.entry(id.clone())
                .and_modify(|(tier, _)| *tier = (*tier).min(2))
                .or_insert((2, updated));
        }
        let kept_disk: HashSet<String> = want.keys().cloned().collect();
        self.kept = Some(kept_disk.clone());

        let open_live: Vec<String> = self
            .open
            .iter()
            .filter(|id| !self.missing.contains(*id))
            .cloned()
            .collect();
        let open_set: HashSet<&str> = open_live.iter().map(String::as_str).collect();

        let mut background: Vec<(u8, std::cmp::Reverse<i64>, String)> = want
            .into_iter()
            .map(|(id, (tier, at))| (tier, std::cmp::Reverse(at), id))
            .collect();
        background.sort();
        if self.settings.cover_active {
            // Only idle threads count against the cap: working, waiting and stopping ones
            // (tiers 1 and 2) all stay live, ahead of the idle ones.
            let cap = self
                .settings
                .max_background_subscriptions
                .unwrap_or(usize::MAX);
            let mut idle = 0;
            background.retain(|(tier, _, _)| {
                if *tier <= 2 {
                    return true;
                }
                idle += 1;
                idle <= cap
            });
        } else if let Some(cap) = self.settings.max_background_subscriptions {
            background.truncate(cap);
        }
        let live_bg: HashSet<String> = background.iter().map(|(_, _, id)| id.clone()).collect();
        let mut subscribe_bg = background;
        let mut watched_priority = HashSet::new();
        for id in &self.watched_parents {
            if self.missing.contains(id) || open_set.contains(id.as_str()) {
                continue;
            }
            let Some(thread) = shell
                .find_thread(id)
                .filter(|t| t.deleted_at.is_none() && own(&t.id))
            else {
                continue;
            };
            if live_bg.contains(id) {
                watched_priority.insert(id.as_str());
            } else {
                let updated = parse_iso8601_epoch_ms(&thread.updated_at).unwrap_or(0);
                subscribe_bg.push((2, std::cmp::Reverse(updated), id.clone()));
            }
        }
        if !watched_priority.is_empty() || subscribe_bg.len() != live_bg.len() {
            for (tier, _, id) in &mut subscribe_bg {
                if watched_priority.contains(id.as_str()) {
                    *tier = (*tier).min(2);
                }
            }
            subscribe_bg.sort();
        }
        self.live_kept = Some(live_bg);

        let mut ranked: Vec<(String, u32)> =
            Vec::with_capacity(open_live.len() + subscribe_bg.len());
        for id in &open_live {
            ranked.push((id.clone(), 0));
        }
        for (idx, (_, _, id)) in subscribe_bg
            .into_iter()
            .filter(|(_, _, id)| !open_set.contains(id.as_str()))
            .enumerate()
        {
            // Rank 0 never waits for an opening slot: only a thread on screen gets it.
            let rank = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            ranked.push((id, rank));
        }
        let live_subscribe: HashSet<String> = ranked.iter().map(|(id, _)| id.clone()).collect();
        for (id, rank) in ranked {
            match self.subscribed.get(&id) {
                Some(now) if *now == rank => {}
                Some(now) if *now == 0 || rank == 0 => {
                    self.subscribe_at_rank(&id, rank);
                }
                // Only the order changes: a stream the server ended or refused stays down.
                Some(_) => {
                    self.connection.rank_thread(&id, rank);
                    self.subscribed.insert(id, rank);
                }
                None => self.subscribe_at_rank(&id, rank),
            }
        }
        // Unsubscribe background threads that fell outside the live cap, while keeping their
        // device rows intact if they are still in `kept_disk` or held in memory.
        let unsubscribing: Vec<String> = self
            .subscribed
            .keys()
            .filter(|id| !live_subscribe.contains(*id))
            .cloned()
            .collect();
        for id in unsubscribing {
            if kept_disk.contains(&id)
                || (self.held.contains_key(&id) && !open_set.contains(id.as_str()))
            {
                self.unsubscribe_only(&id);
            } else {
                self.forget(&id, false);
            }
        }
        // Forget threads that left the kept set (and are neither open, live-subscribed, nor held).
        let leaving_disk: Vec<String> = self
            .index
            .keys()
            .filter(|id| {
                !kept_disk.contains(*id)
                    && !open_set.contains(id.as_str())
                    && !live_subscribe.contains(*id)
            })
            .cloned()
            .collect();
        for id in leaving_disk {
            if !self.held.contains_key(&id) {
                self.forget(&id, false);
            }
        }
        // Reconcile automatic fills: schedule already-synchronized threads that just gained
        // eligibility without waiting for another `Synchronized`, and revoke any that lost it.
        for id in self.subscribed.keys() {
            if self.is_fill_eligible(id) {
                if !previously_eligible.contains(id) && self.is_synchronized(id) {
                    self.fill(id);
                }
            } else {
                self.revoke_fill(id);
            }
        }
        self.revoke_ineligible_fills();
        // A missing thread is never open: `open_thread` clears it and `forget_missing` closes it.
        self.missing.retain(|id| shell.find_thread(id).is_some());
        if conn_client::perf::enabled() {
            self.perf.kept_ranked = true;
            self.check_kept_current();
        }
    }

    /// [`Settings::cover_active`]: adds every thread of `shell` that works or waits on the user,
    /// children and settled threads included, at tier 1 or 2, and keeps a thread that just
    /// stopped at tier 2 while it lingers.
    fn want_active(
        &mut self,
        shell: &ShellState,
        own: &impl Fn(&str) -> bool,
        want: &mut HashMap<String, (u8, i64)>,
    ) {
        let now = std::time::Instant::now();
        let mut active = HashSet::new();
        for thread in shell
            .threads
            .iter()
            .filter(|t| t.deleted_at.is_none() && own(&t.id))
        {
            if self.missing.contains(&thread.id) {
                continue;
            }
            let tier = match shell.activity(&thread.id) {
                ThreadActivity::NeedsAttention => 1,
                ThreadActivity::Working => 2,
                ThreadActivity::Idle | ThreadActivity::Failed
                    if self.live_subagents.contains_key(&thread.id) =>
                {
                    2
                }
                ThreadActivity::Idle | ThreadActivity::Failed => continue,
            };
            let updated = parse_iso8601_epoch_ms(&thread.updated_at).unwrap_or(0);
            want.insert(thread.id.clone(), (tier, updated));
            active.insert(thread.id.clone());
        }
        for id in self.active.difference(&active) {
            if self.subscribed.contains_key(id) {
                self.lingering
                    .entry(id.clone())
                    .or_insert((now + SETTLE_LINGER, now + SETTLE_LINGER_MAX));
            }
        }
        let shown = |id: &str| {
            shell
                .find_thread(id)
                .filter(|t| t.deleted_at.is_none() && own(id))
        };
        self.lingering.retain(|id, (soft, hard)| {
            !active.contains(id)
                && !self.missing.contains(id)
                && self.subscribed.contains_key(id)
                && shown(id).is_some()
                && (now < *soft || (now < *hard && self.catching_up.contains(id)))
        });
        for id in self.lingering.keys() {
            let updated = shown(id)
                .and_then(|t| parse_iso8601_epoch_ms(&t.updated_at))
                .unwrap_or(0);
            want.entry(id.clone())
                .and_modify(|(tier, _)| *tier = (*tier).min(2))
                .or_insert((2, updated));
        }
        self.active = active;
    }

    /// When [`Self::update_kept`] should run again so a thread that stopped leaves its stream;
    /// `None` while none lingers.
    #[must_use]
    pub fn kept_due(&self) -> Option<std::time::Instant> {
        let now = std::time::Instant::now();
        self.lingering
            .values()
            .map(|(soft, hard)| if *soft > now { *soft } else { *hard })
            .min()
    }

    /// How many threads this engine streams, by reason.
    #[must_use]
    pub fn coverage(&self) -> Coverage {
        let open: HashSet<&str> = self.open.iter().map(String::as_str).collect();
        let background = || {
            self.subscribed
                .keys()
                .filter(|id| !open.contains(id.as_str()))
        };
        let lingering = background()
            .filter(|id| self.lingering.contains_key(*id))
            .count();
        let active = background().filter(|id| self.active.contains(*id)).count();
        Coverage {
            subscribed: self.subscribed.len(),
            active: active + lingering,
            idle: background().count() - active - lingering,
            lingering,
            catching_up: self.catching_up.len(),
        }
    }

    /// Drops a thread the server refused as missing/deleted: unsubscribes it in the driver so
    /// reconnects never retry it, records it as missing so `update_kept` will not re-subscribe
    /// it on subsequent shell bursts, removes its device rows, and clears in-memory state.
    /// Returns `false` when `generation` belongs to a superseded stream.
    pub fn forget_missing(&mut self, id: &str, generation: Option<u64>) -> bool {
        if !self.is_current_generation(id, generation) {
            return false;
        }
        self.revoke_fill(id);
        self.missing.insert(id.to_owned());
        self.open.retain(|open| open != id);
        self.subscribed.remove(id);
        self.sub_generation.remove(id);
        self.catching_up.remove(id);
        self.resetting.remove(id);
        self.stale.remove(id);
        self.loading.remove(id);
        self.in_flight.remove(id);
        self.perf.current_on_load.remove(id);
        self.perf.synchronized.remove(id);
        if let Some(kept) = &mut self.kept {
            kept.remove(id);
        }
        if let Some(live_kept) = &mut self.live_kept {
            live_kept.remove(id);
        }
        self.connection.unsubscribe_thread(id);
        self.index.remove(id);
        self.committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        self.write(
            id,
            ThreadWrite {
                forget: true,
                ..ThreadWrite::default()
            },
        );
        self.forget_turns_cache(id);
        self.held.remove(id);
        self.recent.retain(|recent| recent != id);
        self.live_subagents.remove(id);
        self.watched_parents.remove(id);
        true
    }

    /// Drops a thread from the device. A deleted thread also leaves memory; a settled one may
    /// stay among the recently closed until the memory limit drops it.
    fn forget(&mut self, id: &str, deleted: bool) {
        self.revoke_fill(id);
        if self.subscribed.remove(id).is_some() && !self.open.iter().any(|open| open == id) {
            self.connection.unsubscribe_thread(id);
        }
        self.sub_generation.remove(id);
        self.catching_up.remove(id);
        self.resetting.remove(id);
        self.stale.remove(id);
        self.in_flight.remove(id);
        self.perf.current_on_load.remove(id);
        self.perf.synchronized.remove(id);
        self.index.remove(id);
        self.live_subagents.remove(id);
        if deleted {
            self.watched_parents.remove(id);
        }
        self.committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        self.write(
            id,
            ThreadWrite {
                forget: true,
                ..ThreadWrite::default()
            },
        );
        self.forget_turns_cache(id);
        if deleted && !self.open.iter().any(|open| open == id) {
            self.held.remove(id);
            self.recent.retain(|recent| recent != id);
        }
    }

    fn forget_turns_cache(&self, id: &str) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let turns = self.turns_cache.clone();
            let env = self.env.clone();
            let tid = id.to_owned();
            handle.spawn(async move {
                let _ = turns.forget_thread(&env, &tid).await;
            });
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.revoke_all_fills();
    }
}

/// Whether a `StreamEnded` error on `orchestration.subscribeThread` means the server no longer
/// holds the thread (deleted or unknown), so the client should forget it rather than retrying
/// or surfacing an error.
#[must_use]
pub fn is_thread_not_found_error(error: &str) -> bool {
    fn value_is_not_found(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().any(value_is_not_found),
            Value::Object(map) => {
                if let Some(tag) = map.get("_tag").and_then(Value::as_str)
                    && matches!(
                        tag,
                        "ProjectionStoreThreadNotFoundError" | "EnvironmentResourceNotFoundError"
                    )
                {
                    return true;
                }
                if let Some(code) = map.get("code").and_then(Value::as_str)
                    && matches!(code, "not_found" | "thread_not_found")
                {
                    return true;
                }
                if let Some(reason) = map.get("reason").and_then(Value::as_str)
                    && reason == "thread_not_found"
                {
                    return true;
                }
                if let Some(message) = map.get("message").and_then(Value::as_str)
                    && text_is_not_found(message)
                {
                    return true;
                }
                map.get("error").is_some_and(value_is_not_found)
                    || map.get("cause").is_some_and(value_is_not_found)
            }
            Value::String(text) => text_is_not_found(text),
            _ => false,
        }
    }

    fn text_is_not_found(text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        lower.contains("does not exist")
            || lower.contains("not found")
            || lower.contains("thread_not_found")
    }

    serde_json::from_str::<Value>(error).map_or_else(
        |_| text_is_not_found(error),
        |value| value_is_not_found(&value),
    )
}

/// What the device can draw before its connection exists.
#[derive(Debug, Default)]
pub struct Peek {
    pub shell: Option<ShellState>,
    pub thread: Option<ThreadState>,
}

/// Reads the saved thread list and `thread`'s stored window without writing, to draw at launch
/// while the connection is still being found. Neither is synchronized. Empty when the file is
/// missing, of another schema, or busy.
pub async fn peek(path: &Path, env: &str, thread: Option<&str>) -> Peek {
    let Ok((pool, indexed)) = db::open_existing(path).await else {
        return Peek::default();
    };
    let shell = db::read_shell(&pool, env)
        .await
        .ok()
        .flatten()
        .and_then(|bytes| saved_shell(&bytes, env));
    let thread = match thread {
        Some(id) => db::read_window(&pool, env, id, None, indexed)
            .await
            .ok()
            .flatten()
            .map(|window| held_from(id, window).state),
        None => None,
    };
    pool.close().await;
    Peek { shell, thread }
}

/// A saved thread list for `env`: drawn at once, current only when the server's shell arrives.
fn saved_shell(bytes: &[u8], env: &str) -> Option<ShellState> {
    let saved = conn_state::environments::LinkedShellSnapshot::from_json(bytes)
        .filter(|saved| saved.environment_id == env)?;
    // Named as the server named it, so a task another machine delegated from a thread with the
    // same id does not flag this machine's thread before the server's shell arrives.
    let named = saved.configured_environment_id.clone();
    let mut shell = saved.into_shell();
    if let Some(id) = named {
        shell.name_environment(&id);
    }
    shell.synchronized = false;
    Some(shell)
}

#[derive(Default)]
struct HistoryControls {
    runs: Vec<conn_contract::OrchestrationV2Run>,
    checkpoints: Vec<conn_contract::OrchestrationV2Checkpoint>,
    messages: Vec<conn_contract::OrchestrationV2ConversationMessage>,
}

/// A server or device page and the cached controls for its visible rows.
fn history_page(
    id: &str,
    window: Window,
) -> Result<(OrchestrationV2ThreadHistoryPage, HistoryControls), serde_json::Error> {
    let mut controls = HistoryControls::default();
    let more = window.more_local || window.older.is_some();
    let mut subagents = Vec::new();
    for row in window.control {
        match row.kind.as_str() {
            "runs" => controls.runs.push(from_json(row.body)?),
            "checkpoints" => controls.checkpoints.push(from_json(row.body)?),
            "messages" => controls.messages.push(from_json(row.body)?),
            "subagents" => subagents.push(row.body),
            _ => {}
        }
    }
    if let Some(page) = window.page {
        return Ok((page, controls));
    }
    let mut page = Map::new();
    page.insert("snapshotSequence".into(), json!(window.cursor.unwrap_or(0)));
    page.insert("items".into(), rows::visible_rows(id, window.timeline));
    page.insert("nextCursor".into(), json!(window.older));
    page.insert("hasMoreHistory".into(), json!(more));
    if window.newer {
        page.insert("hasNewer".into(), json!(true));
    }
    page.insert("subagents".into(), Value::Array(subagents));
    Ok((from_json(Value::Object(page))?, controls))
}

#[derive(Default)]
struct FillState {
    next_token: u64,
    active: HashMap<String, FillEntry>,
}

struct FillEntry {
    token: u64,
    cancel: oneshot::Sender<()>,
}

impl FillState {
    fn revoke(&mut self, thread: &str) {
        if let Some(entry) = self.active.remove(thread) {
            let _ = entry.cancel.send(());
        }
    }

    fn revoke_all(&mut self) {
        for (_, entry) in self.active.drain() {
            let _ = entry.cancel.send(());
        }
    }

    fn retain_eligible(&mut self, mut keep: impl FnMut(&str) -> bool) {
        let drop_ids: Vec<String> = self.active.keys().filter(|id| !keep(id)).cloned().collect();
        for id in drop_ids {
            self.revoke(&id);
        }
    }
}

struct FillGuard {
    thread: String,
    token: u64,
    filling: std::sync::Arc<std::sync::Mutex<FillState>>,
}

impl Drop for FillGuard {
    fn drop(&mut self) {
        let mut filling = self
            .filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if filling
            .active
            .get(&self.thread)
            .is_some_and(|entry| entry.token == self.token)
        {
            filling.active.remove(&self.thread);
        }
    }
}

/// One bounded fill pass of [`Engine::fill`], off the engine on its runtime.
struct Fill {
    guard: FillGuard,
    want: usize,
    jobs: mpsc::UnboundedSender<Job>,
    connection: Connection,
    gate: std::sync::Arc<tokio::sync::Semaphore>,
    cancelled: oneshot::Receiver<()>,
}

impl Fill {
    fn is_active(&self) -> bool {
        self.guard
            .filling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .get(&self.guard.thread)
            .is_some_and(|entry| entry.token == self.guard.token)
    }

    async fn run(mut self) {
        if !self.is_active() {
            return;
        }
        let gate = std::sync::Arc::clone(&self.gate);
        let _permit = tokio::select! {
            biased;
            _ = &mut self.cancelled => return,
            permit = gate.acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            }
        };
        if !self.is_active() {
            return;
        }
        let started = std::time::Instant::now();
        let (pages, turns) = self.pages().await;
        if pages > 0 {
            conn_client::perf_log!(
                "sync.ready thread={} pages={pages} turns={turns} +{:.1}ms",
                self.guard.thread,
                conn_client::perf::ms_since(started)
            );
        }
    }

    /// Returns the pages written and the turns the device then held, as far as measured.
    async fn pages(&mut self) -> (usize, usize) {
        let mut written = 0;
        let mut turns = 0;
        let mut last: Option<String> = None;
        for _ in 0..READY_PAGES_PER_PASS {
            if !self.is_active() {
                break;
            }
            let (reply, rx) = oneshot::channel();
            let job = Job::Depth {
                thread: self.guard.thread.clone(),
                want: self.want,
                reply,
            };
            if self.jobs.send(job).is_err() {
                break;
            }
            let depth = tokio::select! {
                biased;
                _ = &mut self.cancelled => break,
                depth = rx => match depth.ok().flatten() {
                    Some(depth) => depth,
                    None => break,
                }
            };
            turns = depth.turns;
            // An empty tail has no place to attach a page, and a cursor that did not move
            // means the last page could not attach: stop rather than fetch it again.
            let Some(older) = depth
                .older
                .filter(|older| depth.turns < self.want && last.as_ref() != Some(older))
                .filter(|_| depth.floor.is_some())
            else {
                break;
            };
            if !self.is_active() {
                break;
            }
            last = Some(older.clone());
            let page = tokio::select! {
                biased;
                _ = &mut self.cancelled => break,
                page = self.connection.fetch_thread_history_page(&self.guard.thread, &older) => match page {
                    Ok(page) => page,
                    Err(_) => break,
                }
            };
            if !self.is_active() {
                break;
            }
            let Some(write) = page_write(&self.guard.thread, &page, depth.floor) else {
                break;
            };
            let (reply, rx) = oneshot::channel();
            let job = Job::Extend {
                thread: self.guard.thread.clone(),
                older,
                write,
                reply,
            };
            if self.jobs.send(job).is_err() {
                break;
            }
            let extended = tokio::select! {
                biased;
                _ = &mut self.cancelled => break,
                extended = rx => extended.unwrap_or(false),
            };
            if extended {
                written += 1;
            }
        }
        (written, turns)
    }
}

fn held_from(id: &str, window: Window) -> Held {
    let source = if window.timeline.is_empty() {
        "server"
    } else {
        "device"
    };
    let floor = window.timeline.first().and_then(|row| row.ord);
    let more = window.more_local || window.older.is_some();
    let projection = rows::projection(id, window.record, window.timeline, window.control);
    let mut state = ThreadState::new(id);
    let mut snapshot = Map::new();
    snapshot.insert("kind".into(), json!("snapshot"));
    snapshot.insert("snapshotSequence".into(), json!(window.cursor.unwrap_or(0)));
    snapshot.insert("projection".into(), projection);
    snapshot.insert("hasMoreHistory".into(), json!(more));
    snapshot.insert("historyCursor".into(), json!(window.older));
    let snapshot = Value::Object(snapshot);
    // The snapshot struct itself, not the item union, whose `Deserialize` copies the whole
    // window into a second DOM first (`conn_client`'s `decode_thread_stream_item`).
    match serde_json::from_value::<conn_contract::OrchestrationV2ThreadStreamItemSnapshot>(snapshot)
    {
        Ok(snapshot) => {
            // Ready to draw, not caught up: `synchronized` waits for the stream's own marker,
            // so the syncing bar shows until the thread is current.
            state.apply(Item::Snapshot(snapshot));
        }
        Err(e) => eprintln!("conn-cache: stored window of {id} does not decode: {e}"),
    }
    Held {
        state,
        floor,
        source,
    }
}

/// The database task: commits pending thread writes in one transaction, moves the resume
/// cursors, serves reads before multi-MB shell saves so thread opens are never head-of-line
/// blocked, runs incremental vacuum after deletions/evictions, and signals flush waiters.
async fn run(
    pool: SqlitePool,
    read_pool: SqlitePool,
    env: String,
    connection: Connection,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    committed_at: Committed,
) {
    let mut batch: HashMap<String, ThreadWrite> = HashMap::new();
    let mut reads: Reads = vec![];
    let mut flushes: Flushes = vec![];
    let mut fills: Fills = vec![];
    // Threads whose rows a failed write lost: their cursor stays until a fresh window, so a
    // later write cannot move it past the lost change.
    let mut frozen: HashSet<String> = HashSet::new();
    let mut shell: Option<Box<ShellState>> = None;
    let mut vacuum_due = false;
    let mut read_turns = 0u32;
    let mut closed = false;
    loop {
        if batch.is_empty()
            && reads.is_empty()
            && fills.is_empty()
            && flushes.is_empty()
            && shell.is_none()
            && !vacuum_due
        {
            if closed {
                return;
            }
            match jobs.recv().await {
                Some(job) => take(
                    job,
                    &mut batch,
                    &mut reads,
                    &mut shell,
                    &mut flushes,
                    &mut fills,
                ),
                None => return,
            }
        }
        // A read, a flush or the thread list goes at once; writes alone wait a moment for more,
        // so a streaming turn commits a few times a second rather than on every token.
        let due = tokio::time::Instant::now() + WRITE_WINDOW;
        loop {
            while let Ok(job) = jobs.try_recv() {
                take(
                    job,
                    &mut batch,
                    &mut reads,
                    &mut shell,
                    &mut flushes,
                    &mut fills,
                );
            }
            if closed
                || !reads.is_empty()
                || !fills.is_empty()
                || !flushes.is_empty()
                || shell.is_some()
                || batch.is_empty()
            {
                break;
            }
            match tokio::time::timeout_at(due, jobs.recv()).await {
                Ok(Some(job)) => take(
                    job,
                    &mut batch,
                    &mut reads,
                    &mut shell,
                    &mut flushes,
                    &mut fills,
                ),
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if !batch.is_empty() {
            let mut writes = std::mem::take(&mut batch);
            let mut had_deletions = false;
            for (thread, write) in &mut writes {
                if write.reset || write.forget {
                    had_deletions = true;
                    frozen.remove(thread);
                } else if frozen.contains(thread) {
                    write.seq = None;
                }
            }
            let threads: Vec<String> = writes.keys().cloned().collect();
            let forgotten: Vec<String> = writes
                .iter()
                .filter(|(_, write)| write.forget)
                .map(|(thread, _)| thread.clone())
                .collect();
            match db::commit(&pool, &env, writes).await {
                Ok(committed) => {
                    if had_deletions {
                        vacuum_due = true;
                    }
                    let mut at = committed_at
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for thread in &forgotten {
                        at.remove(thread);
                    }
                    for (thread, seq) in committed {
                        at.insert(thread.clone(), seq);
                        connection.set_thread_cursor(&thread, seq);
                    }
                }
                // The cursors stay; the next catch-up sends these changes again.
                Err(e) => {
                    eprintln!("conn-cache: write failed: {e}");
                    frozen.extend(threads);
                }
            }
        }
        // Fill passes measure and extend after the writes before them, between reads.
        for fill in fills.drain(..) {
            match fill {
                FillJob::Depth {
                    thread,
                    want,
                    reply,
                } => {
                    let depth = if frozen.contains(&thread) {
                        None
                    } else {
                        db::depth(&read_pool, &env, &thread, want)
                            .await
                            .ok()
                            .flatten()
                    };
                    let _ = reply.send(depth);
                }
                FillJob::Extend {
                    thread,
                    older,
                    write,
                    reply,
                } => {
                    let written = !frozen.contains(&thread)
                        && db::extend(&pool, &env, &thread, &older, write)
                            .await
                            .inspect_err(|e| eprintln!("conn-cache: fill failed: {e}"))
                            .unwrap_or(false);
                    let _ = reply.send(written);
                }
            }
        }
        // Serve reads before shell saves so multi-MB shell JSON never blocks thread opens, but
        // only for a few turns in a row, so reads that keep coming cannot starve the rest.
        if !reads.is_empty() {
            read_turns += 1;
        }
        for (thread, read, reply) in reads.drain(..) {
            let mut window = db::read_page(&read_pool, &env, &thread, &read, true)
                .await
                .ok()
                .flatten();
            if let Some(window) = &mut window {
                window.incomplete = frozen.contains(&thread);
            }
            let _ = reply.send(window);
        }
        // Flushes taken from here on may follow jobs this turn has not done yet.
        let answerable = flushes.len();
        while let Ok(job) = jobs.try_recv() {
            take(
                job,
                &mut batch,
                &mut reads,
                &mut shell,
                &mut flushes,
                &mut fills,
            );
        }
        if !reads.is_empty() && read_turns < MAX_READ_TURNS {
            continue;
        }
        read_turns = 0;
        if let Some(list) = shell.take() {
            let mut saved =
                conn_state::environments::LinkedShellSnapshot::capture_inventory(&env, &list);
            saved.configured_environment_id = list.server_environment_id().map(str::to_owned);
            drop(list);
            match saved.to_json() {
                Ok(bytes) => {
                    if let Err(e) = db::write_shell(&pool, &env, &bytes).await {
                        eprintln!("conn-cache: shell save failed: {e}");
                    }
                }
                Err(e) => eprintln!("conn-cache: shell save failed: {e}"),
            }
        }
        // One bounded pass per turn, so jobs that came meanwhile go before the next one.
        if vacuum_due {
            vacuum_due = db::incremental_vacuum(&pool).await.unwrap_or(false);
        }
        for reply in flushes.drain(..answerable) {
            let _ = reply.send(());
        }
    }
}

type Reads = Vec<(String, Read, oneshot::Sender<Option<Window>>)>;
type Flushes = Vec<oneshot::Sender<()>>;
type Fills = Vec<FillJob>;

/// A [`Job::Depth`] or [`Job::Extend`] waiting for the database task.
enum FillJob {
    Depth {
        thread: String,
        want: usize,
        reply: oneshot::Sender<Option<db::Depth>>,
    },
    Extend {
        thread: String,
        older: String,
        write: ThreadWrite,
        reply: oneshot::Sender<bool>,
    },
}

fn take(
    job: Job,
    batch: &mut HashMap<String, ThreadWrite>,
    reads: &mut Reads,
    shell: &mut Option<Box<ShellState>>,
    flushes: &mut Flushes,
    fills: &mut Fills,
) {
    match job {
        Job::Write(thread, write) => match batch.get_mut(&thread) {
            Some(earlier) => earlier.merge(write),
            None => {
                batch.insert(thread, write);
            }
        },
        Job::Read {
            thread,
            read,
            reply,
        } => reads.push((thread, read, reply)),
        Job::Shell(list) => *shell = Some(list),
        Job::Flush(reply) => flushes.push(reply),
        Job::Depth {
            thread,
            want,
            reply,
        } => fills.push(FillJob::Depth {
            thread,
            want,
            reply,
        }),
        Job::Extend {
            thread,
            older,
            write,
            reply,
        } => fills.push(FillJob::Extend {
            thread,
            older,
            write,
            reply,
        }),
    }
}

/// Tag misses too. A delayed offline failure must not clear a newer request
/// for the same thread after it has closed and reopened.
fn tagged(window: Option<Window>, ticket: u64) -> Window {
    let mut window = window.unwrap_or_default();
    window.request = ticket;
    window
}

async fn load_page(
    connection: &Connection,
    pool: &SqlitePool,
    env: &str,
    thread: &str,
    read: &Read,
    device: Option<Window>,
    cursor: Option<String>,
) -> Result<Option<Window>, conn_client::ClientError> {
    if device.as_ref().is_some_and(|w| {
        !w.timeline.is_empty() || w.latest || (matches!(read, Read::Newer(_)) && !w.newer)
    }) {
        return Ok(device);
    }
    let boundary = device.as_ref().and_then(|w| w.boundary);
    let page = match read {
        Read::Open | Read::Latest | Read::TurnsBefore(_) => return Ok(None),
        Read::Around(id) => connection.fetch_thread_history_around(thread, id).await?,
        Read::Newer(id) => connection.fetch_thread_history_after(thread, id).await?,
        Read::Older(_) | Read::Before(_) => {
            if let Some(cursor) = device.and_then(|w| w.older).or(cursor) {
                connection
                    .fetch_thread_history_page(thread, &cursor)
                    .await?
            } else if let Read::Older(edge) = read {
                connection.fetch_thread_history_before(thread, edge).await?
            } else {
                return Ok(None);
            }
        }
    };
    let mut window = server_window(thread, page, boundary);
    if let Some(span) = window.store.as_ref().and_then(|write| write.spans.first()) {
        window.control = db::read_controls(pool, env, thread, read, true, &span.rows)
            .await
            .unwrap_or_default();
    }
    // Inherited positions are relative to the *following* device row. A
    // disconnected fork seek or a forward page has no such coordinate.
    // Never let its synthetic positions overlap the cached tail.
    if (!matches!(read, Read::Older(_) | Read::Before(_)) || boundary.is_none())
        && window.store.as_ref().is_some_and(|write| {
            write
                .spans
                .iter()
                .flat_map(|span| &span.rows)
                .any(|row| row.kind == rows::SHOWN)
        })
    {
        window.store = None;
    }
    Ok(Some(window))
}

/// A history fetch never advances the stream's resume sequence. Only a
/// successfully applied reply can extend the reader's stored range.
fn page_write(
    thread: &str,
    page: &OrchestrationV2ThreadHistoryPage,
    boundary: Option<f64>,
) -> Option<ThreadWrite> {
    let Value::Array(items) = serde_json::to_value(&page.items).ok()? else {
        return None;
    };
    let mut timeline = rows::timeline_rows(thread, items, boundary.unwrap_or(0.0));
    let lo = timeline.first()?.ord?;
    let hi = timeline.last()?.ord?;
    for sub in page.subagents.iter().flatten() {
        timeline.push(rows::row("subagents", serde_json::to_value(sub).ok()?));
    }
    let mut write = ThreadWrite::default();
    write.spans.push(Span {
        rows: timeline,
        lo: boundary.map_or(lo, |edge| edge.min(lo)),
        hi: boundary.map_or(hi, |edge| edge.max(hi)),
        older: page.next_cursor.clone(),
    });
    Some(write)
}

fn server_window(
    thread: &str,
    page: OrchestrationV2ThreadHistoryPage,
    floor: Option<f64>,
) -> Window {
    Window {
        store: page_write(thread, &page, floor),
        page: Some(page),
        ..Window::default()
    }
}

#[cfg(test)]
mod tests {
    mod history;
    use super::*;

    fn stream(name: &str) -> Vec<Value> {
        let path = format!(
            "{}/../conn-state/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(path).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    fn connection(rt: &tokio::runtime::Handle) -> Connection {
        let config = conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:9").unwrap_or_else(|_| unreachable!()),
            credential: conn_client::Credential::Bearer("test".into()),
        };
        Connection::start(config, rt).0
    }

    async fn engine(path: &Path, settings: Settings) -> Engine {
        let rt = tokio::runtime::Handle::current();
        Engine::open(path, "env", connection(&rt), settings)
            .await
            .unwrap_or_else(|e| panic!("open: {e}"))
    }

    /// Waits until the database task has committed everything queued so far.
    async fn settle(engine: &Engine, _thread: &str) {
        engine.flush().await;
    }

    async fn open(engine: &mut Engine, thread: &str) {
        if let Some(window) = engine.open_thread(thread) {
            let window = window.await.ok().flatten();
            engine.finish_open(thread, window);
        }
    }

    fn entries(state: &ThreadState) -> Vec<String> {
        state.entries.iter().map(|e| format!("{e:?}")).collect()
    }

    /// The device copy reads back as what the stream built in memory: a snapshot and its
    /// events, stored, then opened by a new engine on the same file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_reopened_thread_draws_what_the_stream_built() {
        for fixture in ["thread_turn_stream.json", "thread_permission_stream.json"] {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
            let path = dir.path().join("local.sqlite3");
            let items = stream(fixture);
            assert!(!items.is_empty(), "{fixture}");
            let thread = items[0]["projection"]["thread"]["id"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let mut live = ThreadState::new(&thread);
            let mut first = engine(&path, Settings::default()).await;
            open(&mut first, &thread).await;
            for item in &items {
                let item: Item = from_json(item.clone()).unwrap_or_else(|e| panic!("{e}"));
                live.apply(item.clone());
                first.handle(&thread, item);
            }
            assert_eq!(
                entries(first.thread(&thread).unwrap_or(&live)),
                entries(&live)
            );
            settle(&first, &thread).await;
            let first_cursor = first.cursor(&thread);
            drop(first);

            // At launch, before any connection: the same rows, read without writing.
            let peeked = peek(&path, "env", Some(&thread))
                .await
                .thread
                .unwrap_or_else(|| panic!("peeked"));
            assert_eq!(entries(&peeked), entries(&live), "{fixture}");
            assert!(!peeked.synchronized, "drawn, not current");

            let mut second = engine(&path, Settings::default()).await;
            let last = items.iter().filter_map(|i| i["sequence"].as_i64()).max();
            assert_eq!(
                second.index.get(&thread).and_then(|ix| ix.cursor),
                last,
                "cursor moved with the rows"
            );
            assert_eq!(
                first_cursor, last,
                "{fixture}: the engine resumes from the commit"
            );
            open(&mut second, &thread).await;
            let reopened = second
                .thread(&thread)
                .unwrap_or_else(|| panic!("in memory"));
            assert_eq!(entries(reopened), entries(&live), "{fixture}");
            assert_eq!(reopened.working, live.working);
            assert_eq!(reopened.pending_requests.len(), live.pending_requests.len());
        }
    }

    /// A live rollback hides rows the device holds: the cursor stays until a fresh window
    /// replaces them, so a kill in between still gets the reset on the next catch-up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_live_rollback_holds_the_cursor_until_a_fresh_window() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        let snapshot_seq = items[0]["snapshotSequence"].as_i64();
        let run = items
            .iter()
            .find(|item| item["event"]["type"] == "run.updated")
            .cloned()
            .unwrap_or_default();
        let mut rolled = run.clone();
        rolled["sequence"] = json!(9_000_000);
        rolled["event"]["payload"]["status"] = json!("rolled_back");
        engine.handle(&thread, from_json(rolled).unwrap_or_else(|e| panic!("{e}")));
        let mut later = run;
        later["sequence"] = json!(9_000_001);
        engine.handle(&thread, from_json(later).unwrap_or_else(|e| panic!("{e}")));
        settle(&engine, &thread).await;
        let cursor =
            |index: HashMap<String, ThreadIndex>| index.get(&thread).and_then(|ix| ix.cursor);
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(cursor(index), snapshot_seq, "no move past a rollback");
        let mut fresh = items[0].clone();
        fresh["snapshotSequence"] = json!(9_000_002);
        engine.handle(&thread, from_json(fresh).unwrap_or_else(|e| panic!("{e}")));
        settle(&engine, &thread).await;
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(cursor(index), Some(9_000_002), "the fresh window moves it");
        assert!(engine.stale.is_empty() && engine.resetting.is_empty());
    }

    /// A first window that never reached the device leaves no cursor to resume from: opening
    /// the thread asks for a snapshot, not the changes after one it does not hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_lost_first_window_resumes_from_nothing() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&dir.path().join("local.sqlite3"), Settings::default()).await;
        sqlx::query(
            "CREATE TRIGGER boom BEFORE INSERT ON rows BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .execute(&engine.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        assert_eq!(engine.cursor(&thread), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_failed_write_holds_the_cursor_until_a_fresh_window() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        open(&mut engine, &thread).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        sqlx::query(
            "CREATE TRIGGER boom BEFORE INSERT ON rows WHEN NEW.id = 'boom'
             BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .execute(&engine.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let item = items
            .iter()
            .find(|item| item["event"]["type"] == "turn-item.updated")
            .cloned()
            .unwrap_or_default();
        let change = |id: &str, seq: i64| {
            let mut change = item.clone();
            change["sequence"] = json!(seq);
            change["event"]["payload"]["id"] = json!(id);
            from_json::<Item>(change).unwrap_or_else(|e| panic!("{e}"))
        };
        engine.handle(&thread, change("boom", 9_000_000));
        settle(&engine, &thread).await;
        engine.handle(&thread, change("fine", 9_000_001));
        settle(&engine, &thread).await;
        let cursor =
            |index: HashMap<String, ThreadIndex>| index.get(&thread).and_then(|ix| ix.cursor);
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(
            cursor(index),
            items[0]["snapshotSequence"].as_i64(),
            "frozen"
        );
        let reply = engine.latest(&thread).expect("latest").await.expect("read");
        assert!(!engine.finish_seek(&thread, reply));
        assert!(
            engine.resetting.contains(&thread),
            "request a fresh snapshot after a lost write"
        );
        assert!(
            engine
                .thread(&thread)
                .expect("held")
                .entries
                .iter()
                .any(|entry| entry.id() == "boom")
        );
        let mut fresh = items[0].clone();
        fresh["snapshotSequence"] = json!(9_000_002);
        engine.handle(&thread, from_json(fresh).unwrap_or_else(|e| panic!("{e}")));
        settle(&engine, &thread).await;
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(cursor(index), Some(9_000_002), "a fresh window moves it");
    }

    /// An older page asked for before a fresh window replaced the rows is not put on top of
    /// the new window.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn an_older_page_from_before_a_reset_is_dropped() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        let item = items
            .iter()
            .find(|item| item["event"]["type"] == "turn-item.updated")
            .cloned()
            .unwrap_or_default();
        for n in 0..400 {
            let mut change = item.clone();
            change["sequence"] = json!(9_000_000 + n);
            change["event"]["payload"]["id"] = json!(format!("row-{n}"));
            change["event"]["payload"]["ordinal"] = json!(2_000_000 + n);
            engine.handle(&thread, from_json(change).unwrap_or_else(|e| panic!("{e}")));
        }
        open(&mut engine, &thread).await;
        let pending = engine
            .older(&thread)
            .unwrap_or_else(|| panic!("older rows on the device"));
        // Hold the original result across the reset. A reset that wins the
        // race with the SQLite read can legitimately remove its anchor.
        let window = pending.await.ok().flatten();
        assert!(
            window.as_ref().is_some_and(|w| !w.timeline.is_empty()),
            "the page itself arrived"
        );
        let mut fresh = items[0].clone();
        fresh["snapshotSequence"] = json!(9_100_000);
        engine.handle(&thread, from_json(fresh).unwrap_or_else(|e| panic!("{e}")));
        let before = engine.thread(&thread).map_or(0, |s| s.entries.len());
        assert_eq!(engine.finish_older(&thread, window), 0, "dropped");
        assert_eq!(
            engine.thread(&thread).map_or(0, |s| s.entries.len()),
            before
        );
    }

    /// An update of a row below the stored window is not written: on the device it would
    /// sit directly above the window, as if the rows between were there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn an_update_below_the_window_is_not_stored() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        let mut old = items
            .iter()
            .find(|item| item["event"]["type"] == "turn-item.updated")
            .cloned()
            .unwrap_or_default();
        old["sequence"] = json!(9_000_000);
        old["event"]["payload"]["id"] = json!("old-card");
        old["event"]["payload"]["ordinal"] = json!(5);
        engine.handle(&thread, from_json(old).unwrap_or_else(|e| panic!("{e}")));
        settle(&engine, &thread).await;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT id FROM rows WHERE id = 'old-card'")
                .fetch_optional(&engine.pool)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        assert!(stored.is_none(), "not on the device");
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(
            index.get(&thread).and_then(|ix| ix.cursor),
            Some(9_000_000),
            "cursor moves"
        );
    }

    /// Environments on one device file share its connection: their batches queue instead of
    /// one failing on a locked file, and every cursor moves with its rows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn environments_on_one_file_all_commit() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let rt = tokio::runtime::Handle::current();
        let mut engines = vec![];
        for env in ["a", "b", "c", "d"] {
            let engine = Engine::open(&path, env, connection(&rt), Settings::default())
                .await
                .unwrap_or_else(|e| panic!("open: {e}"));
            engines.push(engine);
        }
        for engine in &mut engines {
            for item in &items {
                engine.handle(
                    &thread,
                    from_json(item.clone()).unwrap_or_else(|e| panic!("{e}")),
                );
            }
        }
        for engine in &engines {
            settle(engine, &thread).await;
        }
        let last = items.iter().filter_map(|i| i["sequence"].as_i64()).max();
        for env in ["a", "b", "c", "d"] {
            let index = db::read_index(&engines[0].pool, env)
                .await
                .unwrap_or_default();
            assert_eq!(index.get(&thread).and_then(|ix| ix.cursor), last, "{env}");
        }
    }

    /// The first launch after the upgrade peeks at a version 1 file, which lacks the window
    /// indexes: the open thread still draws from it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_version_1_file_still_draws_at_launch() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        sqlx::raw_sql(
            "DROP INDEX rows_control_run; DROP INDEX rows_control_live; PRAGMA user_version = 1;",
        )
        .execute(&engine.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let peeked = peek(&path, "env", Some(&thread)).await.thread;
        assert!(peeked.is_some_and(|t| !t.entries.is_empty()));
    }

    /// A thread the kept set does not hold leaves its stream when it closes, not only on the
    /// next shell change; a kept one stays subscribed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn closing_an_unkept_thread_unsubscribes_it() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut engine = engine(&dir.path().join("local.sqlite3"), Settings::default()).await;
        engine.close_thread("never-ranked");
        open(&mut engine, "settled").await;
        engine.close_thread("settled");
        assert!(
            engine.subscribed.contains_key("settled"),
            "no kept set yet: kept until judged"
        );
        open(&mut engine, "settled").await;
        engine.update_kept(&ShellState::default());
        assert!(engine.subscribed.contains_key("settled"), "open: kept");
        engine.close_thread("settled");
        assert!(!engine.subscribed.contains_key("settled"), "closed: left");
        engine.index.entry("settled".into()).or_default().cursor = Some(9);
        engine
            .committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("settled".into(), 9);
        open(&mut engine, "settled").await;
        assert!(
            engine.subscribed.contains_key("settled"),
            "reopened from its cursor"
        );
        engine.close_thread("settled");
        engine.update_kept(&ShellState::default());
        assert_eq!(
            engine.cursor("settled"),
            Some(9),
            "a shell change keeps its rows"
        );
        for other in ["x1", "x2", "x3"] {
            open(&mut engine, other).await;
            engine.handle(
                other,
                from_json(json!({"kind": "synchronized"})).unwrap_or_else(|e| panic!("{e}")),
            );
            engine.close_thread(other);
        }
        assert!(engine.thread("settled").is_none(), "left memory");
        assert!(!engine.index.contains_key("settled"), "and the device");
    }

    /// The thread list saved on one launch draws on the next, before the server answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_saved_thread_list_opens_with_the_next_launch() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let mut shell = ShellState::default();
        shell.sequence = Some(42);
        // A task another machine delegated must not flag a same-id thread of this one at launch.
        shell.name_environment("server-env");
        let missing = peek(&path, "env", None).await;
        assert!(missing.shell.is_none() && missing.thread.is_none());
        assert!(!path.exists(), "a peek creates no file");
        let mut first = engine(&path, Settings::default()).await;
        assert!(first.take_saved_shell().is_none());
        assert!(first.shell_save_due(shell.sequence, false));
        first.save_shell(shell.clone());
        assert!(!first.shell_save_due(shell.sequence, false), "unchanged");
        assert!(first.shell_save_due(shell.sequence, true), "at quit");
        settle(&first, "any").await;
        drop(first);
        let peeked = peek(&path, "env", None).await.shell;
        assert_eq!(
            peeked.as_ref().and_then(ShellState::server_environment_id),
            Some("server-env")
        );
        assert_eq!(peeked.map(|shell| shell.sequence), Some(Some(42)));
        assert!(peek(&path, "other", None).await.shell.is_none());
        let mut second = engine(&path, Settings::default()).await;
        let saved = second.take_saved_shell().unwrap_or_else(|| panic!("saved"));
        assert_eq!(saved.sequence, Some(42));
        assert_eq!(saved.server_environment_id(), Some("server-env"));
        assert!(!saved.synchronized, "drawn, not current");
        assert!(second.take_saved_shell().is_none(), "taken once");
    }

    /// A kept thread that caught up in the background opens current: its stream sends no
    /// second `synchronized`, so the syncing bar must not wait for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_thread_caught_up_in_the_background_opens_current() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(
            &path,
            Settings {
                threads_in_memory: Some(0),
                ..Settings::default()
            },
        )
        .await;
        open(&mut engine, &thread).await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        engine.handle(
            &thread,
            from_json(json!({"kind": "synchronized"})).unwrap_or_else(|e| panic!("{e}")),
        );
        engine.close_thread(&thread);
        assert!(engine.thread(&thread).is_none(), "left memory");
        open(&mut engine, &thread).await;
        let state = engine.thread(&thread).unwrap_or_else(|| panic!("reopened"));
        assert!(
            state.synchronized,
            "preview renegotiation keeps the synchronized window"
        );
        assert!(!state.entries.is_empty());
    }

    /// A queued run has no timeline row yet; its prompt and files are in its message, which a
    /// window read from the device must bring along.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_window_brings_the_messages_of_queued_runs() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pool = db::open(&dir.path().join("local.sqlite3"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let mut write = ThreadWrite {
            record: Some(json!({"id": "t", "updatedAt": "2026-11-28T00:00:00.000Z"})),
            seq: Some(1),
            ..ThreadWrite::default()
        };
        write.put(rows::row(
            OWN,
            json!({"id": "i1", "ordinal": 1, "type": "user_message", "runId": "r1"}),
        ));
        write.put(rows::row(
            "runs",
            json!({"id": "r1", "status": "completed"}),
        ));
        write.put(rows::row(
            "runs",
            json!({"id": "r2", "status": "queued", "userMessageId": "m2"}),
        ));
        write.put(rows::row(
            "messages",
            json!({"id": "m2", "runId": "r2", "text": "later, with a file"}),
        ));
        let mut batch = HashMap::new();
        batch.insert("t".to_owned(), write);
        db::commit(&pool, "env", batch)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let window = db::read_window(&pool, "env", "t", None, true)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("a window"));
        assert!(
            window
                .control
                .iter()
                .any(|row| row.kind == "messages" && row.id == "m2")
        );
    }

    /// A long thread's rows: per turn a user and an assistant message, `tools` tool items of
    /// `pad` bytes, its run, attempt, provider turn, subagent and checkpoint; the last run is
    /// live, and one more run is queued with only its message.
    fn long_thread(turns: usize, tools: usize, pad: usize) -> ThreadWrite {
        let mut write = ThreadWrite {
            record: Some(json!({"id": "t", "updatedAt": "2026-11-28T00:00:00.000Z"})),
            seq: Some(1),
            ..ThreadWrite::default()
        };
        let body = "x".repeat(pad);
        let mut ord = 0;
        for turn in 0..turns {
            let run = format!("r{turn}");
            let live = turn + 1 == turns;
            let mut item = |kind: &str, extra: Value| {
                ord += 1;
                let mut it = json!({"id": format!("i{ord}"), "ordinal": ord, "type": kind,
                    "runId": run, "status": "completed"});
                if let (Value::Object(it), Value::Object(extra)) = (&mut it, extra) {
                    it.extend(extra);
                }
                write.put(rows::row(OWN, it));
            };
            item(
                "user_message",
                json!({"messageId": format!("mu{turn}"), "text": body}),
            );
            for _ in 0..tools {
                item("command_execution", json!({"output": body}));
            }
            item(
                "assistant_message",
                json!({"messageId": format!("ma{turn}"), "text": body}),
            );
            let status = if live { "running" } else { "completed" };
            write.put(rows::row("runs", json!({"id": run, "status": status})));
            write.put(rows::row(
                "attempts",
                json!({"id": format!("a{turn}"), "runId": run, "status": status}),
            ));
            write.put(rows::row(
                "providerTurns",
                json!({"id": format!("p{turn}"), "runAttemptId": format!("a{turn}")}),
            ));
            write.put(rows::row(
                "subagents",
                json!({"id": format!("s{turn}"), "runId": run, "prompt": body}),
            ));
            write.put(rows::row(
                "checkpoints",
                json!({"id": format!("c{turn}"), "runId": run}),
            ));
            for id in [format!("mu{turn}"), format!("ma{turn}")] {
                write.put(rows::row(
                    "messages",
                    json!({"id": id, "runId": run, "text": body}),
                ));
            }
        }
        write.put(rows::row(
            "runs",
            json!({"id": "rq", "status": "queued", "userMessageId": "mq"}),
        ));
        write.put(rows::row(
            "messages",
            json!({"id": "mq", "runId": "rq", "text": "queued"}),
        ));
        write.put(rows::row(
            "messages",
            json!({"id": "loose", "text": "no run"}),
        ));
        write
    }

    /// The thread line keeps what a write leaves out: fields patch a stored record, a change
    /// never moves the cursor back, a fresh window does, and `older` changes only when given.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_thread_line_keeps_what_a_write_leaves_out() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pool = db::open(&dir.path().join("local.sqlite3"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let commit = |write: ThreadWrite| {
            let pool = pool.clone();
            async move {
                let mut batch = HashMap::new();
                batch.insert("t".to_owned(), write);
                db::commit(&pool, "env", batch)
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                db::read_index(&pool, "env")
                    .await
                    .unwrap_or_default()
                    .remove("t")
                    .unwrap_or_default()
            }
        };
        let record = json!({"id": "t", "title": "a", "updatedAt": "2026-11-28T00:00:00.000Z"});
        let ix = commit(ThreadWrite {
            record: Some(record),
            seq: Some(10),
            older: Some(Some("c1".into())),
            ..ThreadWrite::default()
        })
        .await;
        assert_eq!((ix.cursor, ix.older.as_deref()), (Some(10), Some("c1")));
        assert!(ix.active_at > 0);
        let ix = commit(ThreadWrite {
            record_fields: Some(json!({"lastVisitedAt": "x"})),
            seq: Some(7),
            opened_at: Some(5),
            ..ThreadWrite::default()
        })
        .await;
        let record = ix.record.unwrap_or_default();
        assert_eq!(
            (record["title"].as_str(), record["lastVisitedAt"].as_str()),
            (Some("a"), Some("x"))
        );
        assert_eq!(
            (ix.cursor, ix.older.as_deref(), ix.opened_at),
            (Some(10), Some("c1"), 5),
            "kept"
        );
        let ix = commit(ThreadWrite {
            reset: true,
            seq: Some(4),
            older: Some(None),
            ..ThreadWrite::default()
        })
        .await;
        assert_eq!(
            (ix.cursor, ix.older, ix.opened_at),
            (Some(4), None, 5),
            "a fresh window"
        );
        assert_eq!(ix.record.unwrap_or_default()["title"], "a");
    }

    /// The control rows a window brings are exactly those of the query before the indexes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn window_control_rows_match_the_scanning_query() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pool = db::open(&dir.path().join("local.sqlite3"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let mut batch = HashMap::new();
        let mut write = long_thread(60, 3, 16);
        write.put(rows::row(
            "messages",
            json!({"id":"outside", "runId":"r59", "text":"not on this page"}),
        ));
        batch.insert("t".to_owned(), write);
        db::commit(&pool, "env", batch)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let window = db::read_window(&pool, "env", "t", None, true)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("a window"));
        let mut runs: Vec<String> = window
            .timeline
            .iter()
            .filter_map(|r| r.run.clone())
            .collect();
        runs.sort();
        runs.dedup();
        let attempts: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM rows WHERE env = 'env' AND thread = 't' AND kind = 'attempts'
             AND run IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&runs).unwrap_or_default())
        .fetch_all(&pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let mut scope = runs.clone();
        scope.extend(attempts);
        let ids: Vec<&str> = window
            .timeline
            .iter()
            .filter_map(|r| r.body["messageId"].as_str())
            .collect();
        let before: Vec<sqlx::sqlite::SqliteRow> = sqlx::query(db::CONTROL_ROWS_SCAN)
            .bind("env")
            .bind("t")
            .bind(serde_json::to_string(&rows::ALWAYS).unwrap_or_default())
            .bind(serde_json::to_string(&scope).unwrap_or_default())
            .bind(serde_json::to_string(&ids).unwrap_or_default())
            .fetch_all(&pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let mut before: Vec<(String, String)> = before
            .iter()
            .map(|row| (sqlx::Row::get(row, 0), sqlx::Row::get(row, 1)))
            .collect();
        let mut now: Vec<(String, String)> = window
            .control
            .iter()
            .map(|r| (r.kind.clone(), r.id.clone()))
            .collect();
        before.sort();
        now.sort();
        assert!(
            now.iter().any(|(k, id)| k == "messages" && id == "mq"),
            "queued message"
        );
        assert!(
            now.iter().any(|(k, _)| k == "providerTurns"),
            "attempt rows"
        );
        assert!(
            !now.iter().any(|(_, id)| id == "loose" || id == "outside"),
            "out of scope"
        );
        assert!(
            now.iter().filter(|(kind, _)| kind == "runs").count() <= runs.len() + 1,
            "only visible and live runs"
        );
        assert_eq!(now, before);
    }

    /// When the device file cannot be opened, the engine runs on a database in memory: threads
    /// still store, open and draw.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn an_engine_in_memory_still_draws_threads() {
        let rt = tokio::runtime::Handle::current();
        let mut engine = Engine::open_in_memory(
            "env",
            connection(&rt),
            Settings {
                threads_in_memory: Some(0),
                ..Settings::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        open(&mut engine, &thread).await;
        assert!(
            engine
                .thread(&thread)
                .is_some_and(|s| !s.entries.is_empty()),
            "drawn from memory"
        );
    }

    /// A stale thread keeps its cursor; a deleted thread leaves the device; closed threads
    /// leave memory past the setting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn stale_deleted_and_evicted_threads() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let snapshot_seq = items[0]["snapshotSequence"].as_i64();
        let mut engine = engine(
            &path,
            Settings {
                threads_in_memory: Some(0),
                ..Settings::default()
            },
        )
        .await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        engine.mark_stale(&thread);
        for item in &items[1..] {
            engine.handle(
                &thread,
                from_json(item.clone()).unwrap_or_else(|e| panic!("{e}")),
            );
        }
        settle(&engine, &thread).await;
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert_eq!(
            index.get(&thread).and_then(|ix| ix.cursor),
            snapshot_seq,
            "stale: no move"
        );

        open(&mut engine, &thread).await;
        assert!(engine.thread(&thread).is_some());
        engine.close_thread(&thread);
        assert!(
            engine.thread(&thread).is_none(),
            "no closed thread kept in memory"
        );

        let fixture = format!(
            "{}/../conn-state/tests/fixtures/thread_deleted_replay.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let fixture: Value =
            serde_json::from_str(&std::fs::read_to_string(fixture).unwrap_or_default())
                .unwrap_or_default();
        let mut deleted = fixture["item"].clone();
        deleted["event"]["threadId"] = json!(thread);
        deleted["event"]["payload"]["id"] = json!(thread);
        engine.handle(
            &thread,
            from_json(deleted).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert!(!index.contains_key(&thread));
        assert!(
            db::read_window(&engine.pool, "env", &thread, None, true)
                .await
                .ok()
                .flatten()
                .is_none()
        );
    }

    /// An update to a row below the window that arrives while `open_thread` is reading from the
    /// device must be filtered against `held.floor` in `finish_open`, just as in `handle`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn finish_open_filters_buffered_updates_below_window_floor() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(
            &path,
            Settings {
                threads_in_memory: Some(0),
                ..Settings::default()
            },
        )
        .await;
        engine.handle(
            &thread,
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        let template = items
            .iter()
            .find(|item| item["event"]["type"] == "turn-item.updated")
            .cloned()
            .unwrap_or_default();
        // Add enough newer rows so the device DB holds more than one window and `held.floor`
        // is above the older rows still on disk.
        for n in 0..300 {
            let mut change = template.clone();
            change["sequence"] = json!(9_000_000 + n);
            change["event"]["payload"]["id"] = json!(format!("recent-{n}"));
            change["event"]["payload"]["ordinal"] = json!(2_000_000 + n);
            engine.handle(&thread, from_json(change).unwrap_or_else(|e| panic!("{e}")));
        }
        settle(&engine, &thread).await;

        let pending = engine
            .open_thread(&thread)
            .unwrap_or_else(|| panic!("loading from device"));
        let window = pending
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("stored window"));
        let floor = window
            .timeline
            .first()
            .and_then(|row| row.ord)
            .unwrap_or_else(|| panic!("window floor"));
        assert!(
            floor > 2_000_000.0,
            "window starts above the oldest stored rows"
        );

        // Buffer an update for a row below `held.floor` (but above `index.floor`) while open is
        // still in flight.
        let mut below = template;
        below["sequence"] = json!(9_001_000);
        below["event"]["payload"]["id"] = json!("older-buffered-row");
        below["event"]["payload"]["ordinal"] = json!(floor - 10.0);
        engine.handle(&thread, from_json(below).unwrap_or_else(|e| panic!("{e}")));

        assert!(engine.finish_open(&thread, Some(window)));
        let state = engine
            .thread(&thread)
            .unwrap_or_else(|| panic!("in memory"));
        assert!(
            !state
                .entries
                .iter()
                .any(|entry| entry.id() == "older-buffered-row"),
            "buffered update below held.floor must not be appended to the open window"
        );
    }

    /// Stale in-flight stream items from a superseded subscription generation (after `reset()`)
    /// cannot clear `resetting`, `stale`, or `catching_up` or mutate device state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn stale_stream_items_after_reset_cannot_clear_resetting_or_catching_up() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        open(&mut engine, &thread).await;
        let gen1 = engine
            .sub_generation
            .get(&thread)
            .copied()
            .unwrap_or_else(|| panic!("subscribed generation"));

        engine.handle_for(
            &thread,
            Some(gen1),
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        engine.handle_for(
            &thread,
            Some(gen1),
            from_json(json!({"kind": "synchronized"})).unwrap_or_else(|e| panic!("{e}")),
        );
        assert!(!engine.catching_up.contains(&thread));

        // Rollback arrives on gen1 -> triggers `reset()` and allocates gen2.
        let run = items
            .iter()
            .find(|item| item["event"]["type"] == "run.updated")
            .cloned()
            .unwrap_or_default();
        let mut rolled = run;
        rolled["sequence"] = json!(9_000_000);
        rolled["event"]["payload"]["status"] = json!("rolled_back");
        engine.handle_for(
            &thread,
            Some(gen1),
            from_json(rolled).unwrap_or_else(|e| panic!("{e}")),
        );
        let gen2 = engine
            .sub_generation
            .get(&thread)
            .copied()
            .unwrap_or_else(|| panic!("reset generation"));
        assert_ne!(
            gen2, gen1,
            "reset allocates a fresh subscription generation"
        );
        assert!(engine.resetting.contains(&thread));
        assert!(engine.stale.contains(&thread));
        assert!(engine.catching_up.contains(&thread));

        // Stale Snapshot and Synchronized still in flight from gen1 must be ignored.
        let mut stale_snapshot = items[0].clone();
        stale_snapshot["snapshotSequence"] = json!(9_000_001);
        assert!(
            !engine.handle_for(
                &thread,
                Some(gen1),
                from_json(stale_snapshot).unwrap_or_else(|e| panic!("{e}")),
            ),
            "stale snapshot ignored"
        );
        assert!(
            !engine.handle_for(
                &thread,
                Some(gen1),
                from_json(json!({"kind": "synchronized"})).unwrap_or_else(|e| panic!("{e}")),
            ),
            "stale synchronized ignored"
        );
        assert!(engine.resetting.contains(&thread), "resetting stays set");
        assert!(engine.stale.contains(&thread), "stale stays set");
        assert!(
            engine.catching_up.contains(&thread),
            "catching_up stays set"
        );

        // Fresh Snapshot + Synchronized on gen2 clears all three flags.
        let mut fresh = items[0].clone();
        fresh["snapshotSequence"] = json!(9_000_002);
        engine.handle_for(
            &thread,
            Some(gen2),
            from_json(fresh).unwrap_or_else(|e| panic!("{e}")),
        );
        assert!(
            !engine.resetting.contains(&thread),
            "fresh snapshot clears resetting"
        );
        assert!(
            !engine.stale.contains(&thread),
            "fresh snapshot clears stale"
        );
        assert!(
            engine.catching_up.contains(&thread),
            "still waiting for synchronized"
        );

        engine.handle_for(
            &thread,
            Some(gen2),
            from_json(json!({"kind": "synchronized"})).unwrap_or_else(|e| panic!("{e}")),
        );
        assert!(
            !engine.catching_up.contains(&thread),
            "gen2 synchronized clears catching_up"
        );
    }

    /// A server `not found` refusal forgets the thread from memory, subscription tracking, and
    /// SQLite, while ignoring stale refusals from an older generation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn forget_missing_drops_dead_threads_and_classifies_not_found_errors() {
        assert!(is_thread_not_found_error(
            r#"[{"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError","message":"Thread t1 does not exist.","threadId":"t1"}}]"#
        ));
        assert!(is_thread_not_found_error(
            r#"[{"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError","message":"Failed to load orchestration V2 thread t1","threadId":"t1","cause":{"_tag":"ProjectionStoreThreadNotFoundError","threadId":"t1"}}}]"#
        ));
        assert!(is_thread_not_found_error("Thread t1 was not found."));
        assert!(!is_thread_not_found_error("not allowed"));
        assert!(!is_thread_not_found_error(
            r#"[{"_tag":"Fail","error":{"_tag":"EnvironmentAuthorizationError","code":"insufficient_scope","message":"Missing scope"}}]"#
        ));

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        open(&mut engine, &thread).await;
        let generation = engine
            .sub_generation
            .get(&thread)
            .copied()
            .unwrap_or_else(|| panic!("generation"));
        engine.handle_for(
            &thread,
            Some(generation),
            from_json(items[0].clone()).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;
        assert!(engine.stored(&thread));

        // Stale generation refusal is ignored.
        assert!(!engine.forget_missing(&thread, Some(generation + 99)));
        assert!(engine.stored(&thread));

        // Current generation refusal forgets the thread completely.
        assert!(engine.forget_missing(&thread, Some(generation)));
        assert!(!engine.stored(&thread));
        assert!(!engine.subscribed.contains_key(&thread));
        assert!(engine.thread(&thread).is_none());
        settle(&engine, &thread).await;
        let index = db::read_index(&engine.pool, "env")
            .await
            .unwrap_or_default();
        assert!(!index.contains_key(&thread), "removed from device DB");
    }

    fn shell_with_threads(threads: &[(&str, &str, &str)]) -> ShellState {
        let template = stream("shell_thread_updates.json")[0]["thread"].clone();
        let mut shell = ShellState::default();
        let rows: Vec<Value> = threads
            .iter()
            .map(|(id, status, updated_at)| {
                let mut row = template.clone();
                row["id"] = json!(id);
                row["title"] = json!(id);
                row["lineage"]["rootThreadId"] = json!(id);
                row["createdAt"] = json!(updated_at);
                row["updatedAt"] = json!(updated_at);
                row["status"] = json!(if *status == "attention" {
                    "waiting"
                } else {
                    *status
                });
                if *status == "attention" {
                    row["pendingRuntimeRequest"] = json!({
                        "id": format!("req-{id}"),
                        "kind": "permission",
                        "createdAt": updated_at,
                    });
                }
                row
            })
            .collect();
        let item = from_json(json!({
            "kind": "snapshot",
            "snapshot": {
                "schemaVersion": 2,
                "snapshotSequence": 100,
                "projects": [],
                "threads": rows,
                "archivedThreads": [],
            }
        }))
        .unwrap_or_else(|e| panic!("{e}"));
        shell.apply(item);
        shell.synchronized = true;
        shell
    }

    /// Background kept-set subscriptions are capped while open threads stay subscribed and
    /// overflow idle threads retain their device rows so opening them catches up from cursor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn background_kept_subscriptions_are_capped_and_overflow_rows_stay_cached() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let mut engine = engine(
            &path,
            Settings {
                threads_in_memory: Some(0),
                max_background_subscriptions: Some(2),
                cover_active: false,
                ready_turns: None,
            },
        )
        .await;
        // Seed an older idle thread on disk with a cursor so we can prove it isn't forgotten.
        engine.index.entry("idle-old".into()).or_default().cursor = Some(42);
        engine
            .committed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("idle-old".into(), 42);

        open(&mut engine, "open-thread").await;
        let shell = shell_with_threads(&[
            ("idle-old", "idle", "2026-11-20T00:00:00.000Z"),
            ("idle-new", "idle", "2026-11-28T00:00:00.000Z"),
            ("working-1", "running", "2026-11-25T00:00:00.000Z"),
            ("attention-1", "attention", "2026-11-21T00:00:00.000Z"),
        ]);
        engine.update_kept(&shell);

        assert_eq!(
            engine.subscribed.get("open-thread"),
            Some(&0),
            "open always subscribed"
        );
        assert!(
            engine.subscribed.contains_key("attention-1"),
            "tier 1 subscribed"
        );
        assert!(
            engine.subscribed.contains_key("working-1"),
            "tier 2 subscribed"
        );
        assert!(
            !engine.subscribed.contains_key("idle-new"),
            "over background cap"
        );
        assert!(
            !engine.subscribed.contains_key("idle-old"),
            "over background cap"
        );
        assert_eq!(
            engine.subscribed.len(),
            3,
            "1 open + 2 capped background subscriptions"
        );
        // Overflow kept threads stay in `kept` and retain their stored cursor on disk.
        assert!(engine.is_kept("idle-old"));
        assert_eq!(engine.cursor("idle-old"), Some(42));

        let before = engine.sub_generation["working-1"];
        open(&mut engine, "working-1").await;
        let active = engine.sub_generation["working-1"];
        assert_ne!(before, active, "opening renegotiates live previews");
        engine.close_thread("working-1");
        assert_ne!(
            active, engine.sub_generation["working-1"],
            "closing drops previews"
        );

        // Opening an overflow idle thread subscribes it at rank 0; closing it unsubscribes
        // immediately without forgetting its cached rows.
        open(&mut engine, "idle-old").await;
        assert_eq!(engine.subscribed.get("idle-old"), Some(&0));
        engine.close_thread("idle-old");
        assert!(!engine.subscribed.contains_key("idle-old"));
        assert_eq!(
            engine.cursor("idle-old"),
            Some(42),
            "rows kept for next open"
        );
    }

    /// `count` threads of one status, the oldest first, a minute apart from `day`.
    fn threads_of(prefix: &str, status: &str, count: usize, day: u32) -> Vec<(String, String)> {
        (0..count)
            .map(|n| {
                (
                    format!("{prefix}-{n:02}"),
                    format!("2026-11-{day:02}T00:{n:02}:00.000Z"),
                )
            })
            .map(|(id, at)| (id, format!("{status}|{at}")))
            .collect()
    }

    /// A shell of `threads` (id, `status|updatedAt`) and `children` (id, parent, status).
    fn shell_with_children(
        threads: &[(String, String)],
        children: &[(&str, &str, &str)],
    ) -> ShellState {
        let mut rows: Vec<(&str, &str, &str)> = threads
            .iter()
            .map(|(id, spec)| {
                let (status, at) = spec.split_once('|').unwrap_or((spec, ""));
                (id.as_str(), status, at)
            })
            .collect();
        rows.extend(
            children
                .iter()
                .map(|(id, _, status)| (*id, *status, "2026-11-01T00:00:00.000Z")),
        );
        let mut shell = shell_with_threads(&rows);
        for (id, parent, _) in children {
            if let Some(child) = shell.threads.iter_mut().find(|t| t.id == *id) {
                let mut lineage =
                    serde_json::to_value(&child.lineage).unwrap_or_else(|e| panic!("{e}"));
                lineage["parentThreadId"] = json!(parent);
                lineage["relationshipToParent"] = json!("subagent");
                child.lineage = serde_json::from_value(lineage).unwrap_or_else(|e| panic!("{e}"));
            }
        }
        shell
    }

    fn covering(cap: usize) -> Settings {
        Settings {
            threads_in_memory: Some(0),
            max_background_subscriptions: Some(cap),
            cover_active: true,
            ready_turns: None,
        }
    }

    /// Desktop's coverage: more running threads than the background cap all stay live, a
    /// running child included, ahead of the idle threads, which alone fill the cap. The same
    /// shell under the default settings (iOS) leaves the oldest running threads without a
    /// stream and never streams a child.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn covering_keeps_every_running_thread_live_and_caps_idle_ones() {
        let mut threads = threads_of("idle", "idle", 24, 27);
        threads.extend(threads_of("run", "running", 26, 20));
        threads.extend(threads_of("ask", "attention", 1, 10));
        let shell = shell_with_children(
            &threads,
            &[
                ("child-run", "run-25", "running"),
                ("child-ask", "run-24", "attention"),
                ("child-idle", "run-23", "idle"),
            ],
        );

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut old = engine(&dir.path().join("old.sqlite3"), Settings::default()).await;
        old.update_kept(&shell);
        assert_eq!(
            old.subscribed.len(),
            20,
            "the old cap counts running threads"
        );
        assert!(
            !old.subscribed.contains_key("run-00"),
            "oldest running thread"
        );
        assert!(!old.subscribed.contains_key("child-run"));
        assert!(!old.subscribed.contains_key("child-ask"));

        let mut engine = engine(&dir.path().join("new.sqlite3"), covering(20)).await;
        engine.update_kept(&shell);
        for n in 0..26 {
            assert!(
                engine.subscribed.contains_key(&format!("run-{n:02}")),
                "run-{n:02}"
            );
        }
        for id in ["ask-00", "child-run", "child-ask"] {
            assert!(engine.subscribed.contains_key(id), "{id}");
        }
        assert!(!engine.subscribed.contains_key("child-idle"), "idle child");
        let idle: Vec<&String> = engine
            .subscribed
            .keys()
            .filter(|id| id.starts_with("idle-"))
            .collect();
        assert_eq!(idle.len(), 20, "idle threads fill the cap: {idle:?}");
        assert!(!engine.subscribed.contains_key("idle-00"), "oldest idle");
        // Questions first, then running, then idle: catch-up opens in this order.
        let rank = |id: &str| engine.subscribed.get(id).copied().unwrap_or(u32::MAX);
        assert!(rank("ask-00").max(rank("child-ask")) < rank("run-00"));
        assert!(rank("run-00") < rank("idle-23"));
        assert_eq!(
            engine.coverage(),
            Coverage {
                subscribed: 49,
                active: 29,
                idle: 20,
                lingering: 0,
                catching_up: 49,
            }
        );
        assert_eq!(engine.kept_due(), None);
    }

    /// A running thread that stops keeps its stream until its last events can land, then
    /// leaves it like any idle thread past the cap: a listed one keeps its rows, a child is
    /// dropped as before. A thread that starts again stops lingering.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_stopped_thread_lingers_then_leaves_its_stream() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut engine = engine(&dir.path().join("local.sqlite3"), covering(1)).await;
        let idle = threads_of("idle", "idle", 2, 27);
        let mut running = idle.clone();
        running.extend(threads_of("run", "running", 2, 20));
        engine.update_kept(&shell_with_children(
            &running,
            &[("child", "run-01", "running")],
        ));
        for id in ["run-00", "run-01", "child"] {
            assert!(engine.subscribed.contains_key(id), "{id}");
            engine.catching_up.remove(id);
        }

        let mut stopped = idle;
        stopped.extend(threads_of("run", "idle", 2, 20));
        let stopped_shell = shell_with_children(&stopped, &[("child", "run-01", "idle")]);
        engine.update_kept(&stopped_shell);
        for id in ["run-00", "run-01", "child"] {
            assert!(engine.subscribed.contains_key(id), "{id} lingers");
        }
        assert_eq!(engine.coverage().lingering, 3);
        let due = engine
            .kept_due()
            .unwrap_or_else(|| panic!("a recheck is due"));
        assert!(due > std::time::Instant::now());

        // `run-01` starts again: it is active, not lingering.
        let mut again = stopped.clone();
        again.retain(|(id, _)| id != "run-01");
        again.extend([(
            "run-01".to_owned(),
            "running|2026-11-20T00:01:00.000Z".to_owned(),
        )]);
        let again_shell = shell_with_children(&again, &[("child", "run-01", "idle")]);
        engine.update_kept(&again_shell);
        assert!(!engine.lingering.contains_key("run-01"));
        assert!(engine.active.contains("run-01"));

        // The linger ends: past the cap, the stopped threads leave their streams.
        let past = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap_or_else(std::time::Instant::now);
        for (soft, hard) in engine.lingering.values_mut() {
            *soft = past;
            *hard = past;
        }
        engine.update_kept(&again_shell);
        assert!(
            !engine.subscribed.contains_key("run-00"),
            "past the idle cap"
        );
        assert!(!engine.subscribed.contains_key("child"));
        assert!(engine.subscribed.contains_key("run-01"), "running again");
        assert!(engine.is_kept("run-00"), "a listed thread keeps its rows");
        assert!(!engine.is_kept("child"), "a child is not kept once idle");
        assert_eq!(engine.kept_due(), None);
        assert_eq!(
            engine.coverage(),
            Coverage {
                subscribed: 2,
                active: 1,
                idle: 1,
                lingering: 0,
                catching_up: 1,
            }
        );
    }

    /// A stopped thread whose stream is still catching up lingers past the short wait, up to
    /// the longer one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_stopped_thread_catching_up_lingers_longer() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut engine = engine(&dir.path().join("local.sqlite3"), covering(0)).await;
        engine.update_kept(&shell_with_children(
            &threads_of("run", "running", 1, 20),
            &[],
        ));
        assert!(engine.catching_up.contains("run-00"));
        let stopped = shell_with_children(&threads_of("run", "idle", 1, 20), &[]);
        engine.update_kept(&stopped);
        let now = std::time::Instant::now();
        let past = now
            .checked_sub(std::time::Duration::from_millis(1))
            .unwrap_or(now);
        if let Some((soft, _)) = engine.lingering.get_mut("run-00") {
            *soft = past;
        }
        engine.update_kept(&stopped);
        assert!(
            engine.subscribed.contains_key("run-00"),
            "still catching up"
        );
        assert!(engine.kept_due().is_some_and(|due| due > now));
        engine.catching_up.remove("run-00");
        engine.update_kept(&stopped);
        assert!(!engine.subscribed.contains_key("run-00"));
    }

    /// Coverage stays within its environment: a merged shell judged for one environment
    /// leaves the other's running threads and children alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn covering_stays_within_its_environment() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut engine = engine(&dir.path().join("local.sqlite3"), covering(20)).await;
        let mut threads = threads_of("here", "running", 2, 20);
        threads.extend(threads_of("there", "running", 2, 20));
        let shell = shell_with_children(
            &threads,
            &[
                ("there-child", "there-00", "running"),
                ("here-child", "here-00", "running"),
            ],
        );
        engine.update_kept_where(&shell, |id| id.starts_with("here"));
        let mut live: Vec<&str> = engine.subscribed.keys().map(String::as_str).collect();
        live.sort_unstable();
        assert_eq!(live, ["here-00", "here-01", "here-child"]);
    }

    /// An open dead thread forgotten via `forget_missing` is skipped by subsequent `update_kept`
    /// bursts even if the shell has not yet dropped it, and does not re-subscribe.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn forget_missing_open_dead_thread_is_not_resubscribed_on_shell_bursts() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let mut engine = engine(&path, Settings::default()).await;
        open(&mut engine, "dead-open").await;
        let generation = engine
            .sub_generation
            .get("dead-open")
            .copied()
            .unwrap_or_else(|| panic!("generation"));
        assert!(engine.forget_missing("dead-open", Some(generation)));
        assert!(!engine.subscribed.contains_key("dead-open"));
        assert!(!engine.open.iter().any(|id| id == "dead-open"), "closed");

        // Even while a stale shell still lists the thread, shell bursts must not re-subscribe it.
        let stale_shell = shell_with_threads(&[
            ("dead-open", "idle", "2026-11-28T00:00:00.000Z"),
            ("alive", "idle", "2026-11-27T00:00:00.000Z"),
        ]);
        engine.update_kept(&stale_shell);
        assert!(
            !engine.subscribed.contains_key("dead-open"),
            "dead thread must not be re-subscribed on shell burst"
        );
        assert!(engine.subscribed.contains_key("alive"));

        // Once the shell drops the thread, `missing` forgets it cleanly.
        let clean_shell = shell_with_threads(&[("alive", "idle", "2026-11-27T00:00:00.000Z")]);
        engine.update_kept(&clean_shell);
        assert!(!engine.missing.contains("dead-open"));

        // Opening it again clears it from `missing` at once, so a missing thread is never open.
        assert!(engine.forget_missing("alive", None));
        open(&mut engine, "alive").await;
        assert!(!engine.missing.contains("alive"));
        assert_eq!(engine.subscribed.get("alive"), Some(&0));
    }

    /// `Job::Read` is served before a queued `Job::Shell` so multi-MB shell saves never
    /// head-of-line block thread opens. On one thread, so the task sees both jobs queued.
    #[tokio::test(flavor = "current_thread")]
    async fn reads_are_served_before_shell_saves() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let items = stream("thread_turn_stream.json");
        let thread = items[0]["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let mut engine = engine(&path, Settings::default()).await;
        let mut snapshot = items[0].clone();
        snapshot["projection"]["thread"]["title"] = json!("before-shell");
        engine.handle(
            &thread,
            from_json(snapshot).unwrap_or_else(|e| panic!("{e}")),
        );
        settle(&engine, &thread).await;

        // A trigger mutates the thread's title the moment `db::write_shell` runs. If `Job::Shell`
        // ran ahead of `Job::Read`, the read would observe `"after-shell"` instead of `"before-shell"`.
        sqlx::query(
            "CREATE TRIGGER mark_shell_write BEFORE INSERT ON shells
             BEGIN
               UPDATE threads SET record = json_set(record, '$.title', 'after-shell');
             END",
        )
        .execute(&engine.pool)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        let mut shell = ShellState::default();
        shell.sequence = Some(777);
        // Enqueue `Job::Shell` first, then `Job::Read`, before yielding to the worker task.
        engine.save_shell(shell);
        let read_pending = engine.read(&thread, None);
        let window = read_pending
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("read returned stored window"));
        assert_eq!(
            window.record["title"], "before-shell",
            "read must be served before the queued shell save runs"
        );
        // `flush()` still waits for the shell save to finish.
        engine.flush().await;
        let after_window = engine
            .read(&thread, None)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("window after shell save"));
        assert_eq!(
            after_window.record["title"], "after-shell",
            "shell save ran after the prioritized read"
        );
        let saved = db::read_shell(&engine.pool, "env")
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .and_then(|bytes| saved_shell(&bytes, "env"));
        assert_eq!(saved.map(|s| s.sequence), Some(Some(777)));
    }

    /// An older server page is drawn as sent, never turned into rows and back: its oldest row
    /// takes the place its rows would, and the device path reads those rows as the same page.
    #[test]
    fn a_server_page_drawn_as_sent_matches_its_rows() {
        let items = stream("thread_turn_stream.json");
        let projection = &items[0]["projection"];
        let thread = projection["thread"]["id"].as_str().unwrap_or("").to_owned();
        let own = projection["visibleTurnItems"][0].clone();
        let mut inherited = own.clone();
        inherited["visibility"] = json!("inherited");
        inherited["sourceThreadId"] = json!("parent");
        let mut later = own.clone();
        later["item"]["id"] = json!("later");
        later["sourceItemId"] = json!("later");
        later["item"]["ordinal"] = json!(own["item"]["ordinal"].as_i64().unwrap_or(0) + 1);
        for visible in [
            vec![own.clone(), later.clone()],
            vec![inherited, own, later],
        ] {
            let visible: Vec<Value> = visible
                .into_iter()
                .enumerate()
                .map(|(position, mut row)| {
                    row["position"] = json!(position);
                    row
                })
                .collect();
            let leading = visible[0]["visibility"].clone();
            let page: OrchestrationV2ThreadHistoryPage = from_json(json!({
                "snapshotSequence": 0, "items": visible, "nextCursor": "older",
                "hasMoreHistory": true, "subagents": [],
            }))
            .unwrap_or_else(|e| panic!("{e}"));
            let rows_of_page = match serde_json::to_value(&page.items) {
                Ok(Value::Array(items)) => items,
                other => panic!("{other:?}"),
            };
            let timeline = rows::timeline_rows(&thread, rows_of_page, 10.0);
            let server = server_window(&thread, page.clone(), Some(10.0));
            assert_eq!(
                server.store.as_ref().and_then(|write| write
                    .spans
                    .iter()
                    .flat_map(|span| &span.rows)
                    .filter_map(|row| row.ord)
                    .reduce(f64::min)),
                timeline.first().and_then(|row| row.ord),
                "{leading}: the same floor"
            );
            let device = Window {
                timeline,
                older: Some("older".into()),
                ..Window::default()
            };
            let (from_rows, _) = history_page(&thread, device).unwrap_or_else(|e| panic!("{e}"));
            let (as_sent, _) = history_page(&thread, server).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(as_sent, page, "{leading}: drawn as sent");
            assert_eq!(
                from_rows, as_sent,
                "{leading}: the rows read back as the page"
            );
        }
    }

    /// A steady stream of reads cannot hold back a queued shell save or flush: after a few read
    /// turns the task saves the list and answers the flush while reads keep coming.
    #[tokio::test(flavor = "current_thread")]
    async fn steady_reads_do_not_starve_shell_saves_or_flushes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const READS: usize = 500;
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut engine = engine(&dir.path().join("local.sqlite3"), Settings::default()).await;
        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let (started_tx, started) = oneshot::channel();
        let mut started_tx = Some(started_tx);
        // Two readers, each asking again as soon as its read is answered, keep a read queued.
        let mut readers = vec![];
        for _ in 0..2 {
            let (jobs, served) = (engine.jobs.clone(), served.clone());
            let mut started_tx = started_tx.take();
            readers.push(tokio::spawn(async move {
                for _ in 0..READS {
                    let (reply, rx) = oneshot::channel();
                    let read = Job::Read {
                        thread: "t".into(),
                        read: Read::Latest,
                        reply,
                    };
                    if jobs.send(read).is_err() || rx.await.is_err() {
                        return;
                    }
                    if served.fetch_add(1, Ordering::SeqCst) > 4
                        && let Some(tx) = started_tx.take()
                    {
                        let _ = tx.send(());
                    }
                }
            }));
        }
        let _ = started.await;
        let mut shell = ShellState::default();
        shell.sequence = Some(777);
        engine.save_shell(shell);
        let before = served.load(Ordering::SeqCst);
        engine.flush().await;
        let during = served.load(Ordering::SeqCst) - before;
        assert!(
            during < 40,
            "the flush waited for {during} reads queued after it"
        );
        let saved = db::read_shell(&engine.pool, "env")
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .and_then(|bytes| saved_shell(&bytes, "env"));
        assert_eq!(saved.map(|s| s.sequence), Some(Some(777)), "shell saved");
        for reader in readers {
            let _ = reader.await;
        }
    }

    /// Client SQLite uses `auto_vacuum = INCREMENTAL`, bounds WAL size with `journal_size_limit`,
    /// and runs `incremental_vacuum` after deletions/evictions to reclaim free pages.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn client_sqlite_configures_incremental_vacuum_and_reclaims_deleted_pages() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("local.sqlite3");
        let engine = engine(&path, Settings::default()).await;
        let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
            .fetch_one(&engine.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(auto_vacuum, 2, "INCREMENTAL auto_vacuum");
        let journal_limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
            .fetch_one(&engine.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(journal_limit, 4_194_304, "4 MiB journal_size_limit");

        // Write a sizable thread and then forget it: incremental_vacuum runs after the deletion.
        let mut batch = HashMap::new();
        batch.insert("big".to_owned(), long_thread(10, 4, 2048));
        db::commit(&engine.pool, "env", batch)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let pages_before: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&engine.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        engine.write(
            "big",
            ThreadWrite {
                forget: true,
                ..ThreadWrite::default()
            },
        );
        engine.flush().await;
        let pages_after: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&engine.pool)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            pages_after < pages_before,
            "incremental_vacuum shrank page_count from {pages_before} to {pages_after}"
        );
    }

    /// Open-thread detail and its open-only `ThreadRecord` fallback retain Conn Server goals across
    /// between-turn updates, cached reopens, delayed/superseded opens, reconnects, missed updates,
    /// cold snapshot restores, and history seeks, while cleared goals stay cleared and superseded
    /// streams cannot resurrect stale goals.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn goal_replay_retains_updates_reopen_recovery_and_guards_stale_streams() {
        use conn_contract::OrchestrationV2ProviderGoalStatus as GoalStatus;
        use conn_state::thread_details::ThreadRecord;

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("goal-replay.sqlite3");
        let fixture = stream("thread_turn_stream.json");
        let base_snap = fixture[0].clone();
        let tid = base_snap["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("t1")
            .to_owned();
        let active_pt = "provider-thread:codex:t1";
        let fixed_ts = "2027-01-15T08:00:00.000Z";

        let goal_json = |objective: &str, status: &str| {
            json!({
                "objective": objective,
                "status": status,
                "tokensUsed": 12,
                "tokenBudget": null,
                "timeUsedSeconds": 3,
            })
        };
        let make_pt = |goal: Option<Value>| {
            let mut row = json!({
                "id": active_pt,
                "driver": "codex",
                "providerInstanceId": "codex",
                "providerSessionId": "provider-session:t1:run:t1:1",
                "appThreadId": tid,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": "idle",
                "firstRunOrdinal": 1,
                "lastRunOrdinal": 1,
                "handoffIds": [],
                "forkedFrom": null,
                "createdAt": fixed_ts,
                "updatedAt": fixed_ts,
            });
            if let Some(goal) = goal {
                row["goal"] = goal;
            }
            row
        };
        let make_snapshot = |seq: i64, goal: Option<Value>| -> Item {
            let mut snap = base_snap.clone();
            snap["snapshotSequence"] = json!(seq);
            snap["projection"]["thread"]["activeProviderThreadId"] = json!(active_pt);
            snap["projection"]["providerThreads"] = json!([make_pt(goal)]);
            snap["projection"]["runs"] = json!([]);
            from_json(snap).unwrap_or_else(|e| panic!("snapshot: {e}"))
        };
        let make_pt_event = |seq: i64, goal: Option<Value>| -> Item {
            from_json(json!({
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": format!("event:{seq}"),
                    "type": "provider-thread.updated",
                    "threadId": tid,
                    "providerInstanceId": "codex",
                    "occurredAt": fixed_ts,
                    "payload": make_pt(goal),
                }
            }))
            .unwrap_or_else(|e| panic!("event: {e}"))
        };
        let sync_item = || -> Item {
            from_json(json!({ "kind": "synchronized" })).unwrap_or_else(|e| panic!("sync: {e}"))
        };
        let empty_shell = ShellState::default();
        let open_goal = |e: &Engine| {
            let state = e.thread(&tid).unwrap_or_else(|| panic!("held thread"));
            let record = ThreadRecord::resolve(&empty_shell, Some(state), &tid)
                .unwrap_or_else(|| panic!("open fallback"));
            assert!(matches!(record, ThreadRecord::Open(_)) && record.listed().is_none());
            (
                state.goal().cloned(),
                state.goal_field().map(|goal| goal.cloned()),
                record.goal().cloned(),
                record.goal_field().map(|goal| goal.cloned()),
            )
        };

        // 1. Empty cold start -> initial snapshot omitting `goal` (old-snapshot compatible).
        let mut e = engine(&path, Settings::default()).await;
        open(&mut e, &tid).await;
        let g = e.sub_generation[&tid];
        assert!(e.handle_for(&tid, Some(g), make_snapshot(20, None)));
        assert!(!e.handle_for(&tid, Some(g), sync_item()));
        let (sg, sf, rg, rf) = open_goal(&e);
        assert_eq!(sg, None);
        assert_eq!(sf, None);
        assert_eq!(rg, None);
        assert_eq!(rf, None);

        // 2. Live between-turn lifecycle at fixed timestamps: Alpha -> Beta -> paused -> complete -> clear.
        for (seq, wire, expected_obj, expected_status, explicit_null) in [
            (
                21,
                Some(goal_json("Alpha", "active")),
                Some("Alpha"),
                Some(GoalStatus::Active),
                false,
            ),
            (
                22,
                Some(goal_json("Beta", "active")),
                Some("Beta"),
                Some(GoalStatus::Active),
                false,
            ),
            (
                23,
                Some(goal_json("Beta", "paused")),
                Some("Beta"),
                Some(GoalStatus::Paused),
                false,
            ),
            (
                24,
                Some(goal_json("Beta", "complete")),
                Some("Beta"),
                Some(GoalStatus::Complete),
                false,
            ),
            (25, Some(Value::Null), None, None, true),
        ] {
            let g = e.sub_generation[&tid];
            assert!(
                e.handle_for(&tid, Some(g), make_pt_event(seq, wire)),
                "goal update at seq {seq} must signal change"
            );
            let (sg, sf, rg, rf) = open_goal(&e);
            assert_eq!(sg, rg);
            assert_eq!(sf, rf);
            assert_eq!(sg.as_ref().map(|x| x.objective.as_str()), expected_obj);
            assert_eq!(sg.as_ref().map(|x| x.status), expected_status);
            if explicit_null {
                assert_eq!(sf, Some(None));
            }
        }
        settle(&e, &tid).await;
        drop(e);

        // 3. Cached reopen after clear (peek + Engine::open + synchronized-only reconnect): cleared stays cleared.
        let peeked = peek(&path, "env", Some(&tid))
            .await
            .thread
            .unwrap_or_else(|| panic!("peeked thread"));
        assert_eq!(peeked.sequence, Some(25));
        assert_eq!(peeked.goal(), None);
        assert_eq!(peeked.goal_field(), Some(None));

        let mut e = engine(&path, Settings::default()).await;
        open(&mut e, &tid).await;
        assert_eq!(e.source(&tid), Some("device"));
        let g = e.sub_generation[&tid];
        assert!(!e.handle_for(&tid, Some(g), sync_item()));
        let (sg, sf, rg, rf) = open_goal(&e);
        assert_eq!(sg, None);
        assert_eq!(sf, Some(None));
        assert_eq!(rg, None);
        assert_eq!(rf, Some(None));

        // 4. Snapshot recovery back to paused (23), reopen with obsolete device ticket refused
        //    and buffered missed clear (25) replayed once the valid ticket finishes.
        let g = e.sub_generation[&tid];
        assert!(e.handle_for(
            &tid,
            Some(g),
            make_snapshot(23, Some(goal_json("Beta", "paused"))),
        ));
        let (sg, _, rg, _) = open_goal(&e);
        assert_eq!(sg.as_ref().map(|x| x.objective.as_str()), Some("Beta"));
        assert_eq!(sg.as_ref().map(|x| x.status), Some(GoalStatus::Paused));
        assert_eq!(sg, rg);
        settle(&e, &tid).await;
        drop(e);

        let mut e = engine(&path, Settings::default()).await;
        let obsolete = e
            .open_thread(&tid)
            .unwrap_or_else(|| panic!("first open"))
            .await
            .unwrap_or_else(|err| panic!("first read: {err}"))
            .unwrap_or_else(|| panic!("first window"));
        e.close_thread(&tid);
        let valid = e
            .open_thread(&tid)
            .unwrap_or_else(|| panic!("second open"))
            .await
            .unwrap_or_else(|err| panic!("second read: {err}"))
            .unwrap_or_else(|| panic!("second window"));
        assert!(
            !e.finish_open(&tid, Some(obsolete)),
            "obsolete ticket ignored"
        );
        let g = e.sub_generation[&tid];
        // Buffered missed clear + synchronized arrive while the valid device read is pending.
        assert!(!e.handle_for(&tid, Some(g), make_pt_event(25, Some(Value::Null))));
        assert!(!e.handle_for(&tid, Some(g), sync_item()));
        assert!(e.finish_open(&tid, Some(valid)));
        let (sg, sf, rg, rf) = open_goal(&e);
        assert_eq!(sg, None);
        assert_eq!(sf, Some(None));
        assert_eq!(rg, None);
        assert_eq!(rf, Some(None));

        // 5. Superseded stream generation cannot resurrect stale Alpha after clear.
        let old_gen = e.sub_generation[&tid];
        assert!(e.resubscribe(&tid));
        let rev_before = e.thread(&tid).unwrap_or_else(|| panic!("held")).revision;
        assert!(!e.handle_for(
            &tid,
            Some(old_gen),
            make_pt_event(21, Some(goal_json("Alpha", "active"))),
        ));
        assert_eq!(
            e.thread(&tid).unwrap_or_else(|| panic!("held")).revision,
            rev_before
        );
        let (sg, sf, _, _) = open_goal(&e);
        assert_eq!(sg, None);
        assert_eq!(sf, Some(None));

        // 6. Valid new Gamma after clear is accepted.
        let g = e.sub_generation[&tid];
        assert!(e.handle_for(
            &tid,
            Some(g),
            make_pt_event(26, Some(goal_json("Gamma", "active"))),
        ));
        let (sg, _, rg, _) = open_goal(&e);
        assert_eq!(sg.as_ref().map(|x| x.objective.as_str()), Some("Gamma"));
        assert_eq!(sg, rg);

        // 7. Delayed latest history page cannot undo seq 27 replacement row omitting `goal`.
        let page = e
            .latest(&tid)
            .unwrap_or_else(|| panic!("latest read"))
            .await
            .unwrap_or_else(|err| panic!("latest page: {err}"));
        assert!(e.handle_for(&tid, Some(g), make_pt_event(27, None)));
        assert!(e.finish_seek(&tid, page));
        let (sg, sf, rg, rf) = open_goal(&e);
        assert_eq!(sg, None);
        assert_eq!(sf, None);
        assert_eq!(rg, None);
        assert_eq!(rf, None);
        settle(&e, &tid).await;
        drop(e);

        // 8. Cold restore on a fresh SQLite file recovers paused (23) then clear (25).
        let cold_path = dir.path().join("cold-goal-replay.sqlite3");
        let mut cold = engine(&cold_path, Settings::default()).await;
        open(&mut cold, &tid).await;
        let cg = cold.sub_generation[&tid];
        assert!(cold.handle_for(
            &tid,
            Some(cg),
            make_snapshot(23, Some(goal_json("Beta", "paused"))),
        ));
        let (sg, _, rg, _) = open_goal(&cold);
        assert_eq!(sg.as_ref().map(|x| x.objective.as_str()), Some("Beta"));
        assert_eq!(sg.as_ref().map(|x| x.status), Some(GoalStatus::Paused));
        assert_eq!(sg, rg);
        assert!(cold.handle_for(&tid, Some(cg), make_snapshot(25, Some(Value::Null))));
        let (sg, sf, rg, rf) = open_goal(&cold);
        assert_eq!(sg, None);
        assert_eq!(sf, Some(None));
        assert_eq!(rg, None);
        assert_eq!(rf, Some(None));

        // 9. Missed-updates catch-up: Alpha (21) -> missed edit -> paused (23), and initial (20) -> full gap -> clear (25).
        assert!(cold.handle_for(
            &tid,
            Some(cg),
            make_snapshot(21, Some(goal_json("Alpha", "active"))),
        ));
        assert!(cold.handle_for(
            &tid,
            Some(cg),
            make_pt_event(23, Some(goal_json("Beta", "paused"))),
        ));
        let (sg, _, _, _) = open_goal(&cold);
        assert_eq!(sg.as_ref().map(|x| x.objective.as_str()), Some("Beta"));
        assert_eq!(sg.as_ref().map(|x| x.status), Some(GoalStatus::Paused));

        assert!(cold.handle_for(&tid, Some(cg), make_snapshot(20, None)));
        assert!(cold.handle_for(&tid, Some(cg), make_pt_event(25, Some(Value::Null))));
        let (sg, sf, _, _) = open_goal(&cold);
        assert_eq!(sg, None);
        assert_eq!(sf, Some(None));
    }

    /// Switching providers between turns clears `activeProviderThreadId`, and subsequent old-row
    /// background roster cleanup (both release-style same-timestamp and restart-style newer
    /// timestamp) must never revive the old goal in live state, cached reopen, or open-only
    /// `ThreadRecord` fallback; genuinely new provider activation promotes only after
    /// `thread.metadata-updated`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn provider_switch_old_roster_cleanup_preserves_cache_and_reopen_parity() {
        use conn_contract::OrchestrationV2ProviderGoalStatus as GoalStatus;
        use conn_state::thread_details::ThreadRecord;

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let fixture = stream("thread_turn_stream.json");
        let base_snap = fixture[0].clone();
        let tid = base_snap["projection"]["thread"]["id"]
            .as_str()
            .unwrap_or("t1")
            .to_owned();
        let fixed_ts = "2027-01-15T08:00:00.000Z";
        let restart_ts = "2027-01-15T08:05:00.000Z";
        let claude_pt = "provider-thread:claudeAgent:t1";
        let codex_pt = "provider-thread:codex:t1";
        let nonempty_roster = json!([{
            "taskId": "bg-1",
            "kind": "command",
            "command": "npm test -- --watch",
            "description": "watch",
            "runId": "run:t1:1",
            "awaited": true,
        }]);
        let beta = json!({
            "objective": "Beta",
            "status": "paused",
            "tokensUsed": 12,
            "tokenBudget": null,
            "timeUsedSeconds": 3,
        });
        let gamma = json!({
            "objective": "Gamma",
            "status": "active",
            "tokensUsed": 20,
            "tokenBudget": null,
            "timeUsedSeconds": 5,
        });
        let make_pt = |id: &str,
                       instance: &str,
                       status: &str,
                       goal: Option<Value>,
                       roster: Value,
                       updated_at: &str| {
            let mut row = json!({
                "id": id,
                "driver": instance,
                "providerInstanceId": instance,
                "providerSessionId": format!("provider-session:{id}"),
                "appThreadId": tid,
                "ownerNodeId": null,
                "nativeThreadRef": null,
                "nativeConversationHeadRef": null,
                "status": status,
                "firstRunOrdinal": 1,
                "lastRunOrdinal": 1,
                "handoffIds": [],
                "forkedFrom": null,
                "pendingBackgroundTasks": roster,
                "createdAt": fixed_ts,
                "updatedAt": updated_at,
            });
            if let Some(goal) = goal {
                row["goal"] = goal;
            }
            row
        };
        let make_ev = |seq: i64, ty: &str, payload: Value| -> Item {
            from_json(json!({
                "kind": "event",
                "sequence": seq,
                "event": {
                    "id": format!("event:{seq}"),
                    "type": ty,
                    "threadId": tid,
                    "occurredAt": fixed_ts,
                    "payload": payload,
                }
            }))
            .unwrap_or_else(|e| panic!("event: {e}"))
        };
        let sync_item = || -> Item {
            from_json(json!({ "kind": "synchronized" })).unwrap_or_else(|e| panic!("sync: {e}"))
        };
        let empty_shell = ShellState::default();

        for (label, db_name, cleanup_ts) in [
            ("release-same-ts", "switch-release.sqlite3", fixed_ts),
            ("restart-new-ts", "switch-restart.sqlite3", restart_ts),
        ] {
            let path = dir.path().join(db_name);
            let mut snap = base_snap.clone();
            snap["snapshotSequence"] = json!(20);
            snap["projection"]["thread"]["providerInstanceId"] = json!("claudeAgent");
            snap["projection"]["thread"]["activeProviderThreadId"] = json!(claude_pt);
            snap["projection"]["providerThreads"] = json!([make_pt(
                claude_pt,
                "claudeAgent",
                "idle",
                Some(beta.clone()),
                nonempty_roster.clone(),
                fixed_ts,
            )]);
            snap["projection"]["runs"] = json!([]);

            let mut e = engine(&path, Settings::default()).await;
            open(&mut e, &tid).await;
            let g = e.sub_generation[&tid];
            assert!(e.handle_for(
                &tid,
                Some(g),
                from_json(snap.clone()).unwrap_or_else(|err| panic!("snap: {err}")),
            ));
            assert!(!e.handle_for(&tid, Some(g), sync_item()));
            assert_eq!(
                e.thread(&tid)
                    .unwrap_or_else(|| panic!("held"))
                    .goal()
                    .map(|x| x.objective.as_str()),
                Some("Beta")
            );

            // Seq 21: between-turns provider switch clears activeProviderThreadId.
            let mut switched = snap["projection"]["thread"].clone();
            switched["providerInstanceId"] = json!("codex");
            switched["activeProviderThreadId"] = Value::Null;
            switched["updatedAt"] = json!(fixed_ts);
            assert!(
                e.handle_for(
                    &tid,
                    Some(g),
                    make_ev(21, "thread.provider-switched", switched.clone()),
                ),
                "{label}: provider-switched away from Beta must signal redraw"
            );

            // Seq 22: old Claude roster cleanup with Beta still set on old row.
            let cleaned = make_pt(
                claude_pt,
                "claudeAgent",
                "idle",
                Some(beta.clone()),
                json!([]),
                cleanup_ts,
            );
            let changed = e.handle_for(
                &tid,
                Some(g),
                make_ev(22, "provider-thread.updated", cleaned),
            );
            assert_eq!(changed, cleanup_ts != fixed_ts, "{label}: redraw signal");

            let live_state = e.thread(&tid).unwrap_or_else(|| panic!("held"));
            let live_open = ThreadRecord::resolve(&empty_shell, Some(live_state), &tid)
                .unwrap_or_else(|| panic!("open"));
            assert_eq!(live_state.goal(), None, "{label}: live goal must stay None");
            assert_eq!(
                live_open.goal(),
                None,
                "{label}: open-only goal must stay None"
            );
            assert_eq!(live_open.goal_field(), None);
            settle(&e, &tid).await;
            drop(e);

            // Cached peek + reopen + synchronized-only reconnect must agree with live (None).
            let peeked = peek(&path, "env", Some(&tid))
                .await
                .thread
                .unwrap_or_else(|| panic!("peeked"));
            assert_eq!(peeked.sequence, Some(22));
            assert_eq!(peeked.goal(), None, "{label}: peeked goal must stay None");
            assert_eq!(peeked.goal_field(), None);

            let mut e = engine(&path, Settings::default()).await;
            open(&mut e, &tid).await;
            assert_eq!(e.source(&tid), Some("device"));
            let g = e.sub_generation[&tid];
            assert!(!e.handle_for(&tid, Some(g), sync_item()));
            let reopened_state = e.thread(&tid).unwrap_or_else(|| panic!("reopened"));
            let reopened_open = ThreadRecord::resolve(&empty_shell, Some(reopened_state), &tid)
                .unwrap_or_else(|| panic!("reopened open"));
            assert_eq!(reopened_state.goal(), None, "{label}: reopened goal None");
            assert_eq!(
                reopened_open.goal(),
                None,
                "{label}: reopened open-only None"
            );
            assert_eq!(reopened_open.goal_field(), None);

            // Seq 23-24: genuinely new Codex provider row + metadata-updated activation.
            assert!(e.handle_for(
                &tid,
                Some(g),
                make_ev(
                    23,
                    "provider-thread.updated",
                    make_pt(
                        codex_pt,
                        "codex",
                        "active",
                        Some(gamma.clone()),
                        json!([]),
                        cleanup_ts,
                    ),
                ),
            ));
            assert_eq!(
                e.thread(&tid).unwrap_or_else(|| panic!("held")).goal(),
                None,
                "{label}: provider-thread.updated alone must not promote Gamma"
            );

            let mut activated = switched;
            activated["activeProviderThreadId"] = json!(codex_pt);
            assert!(
                e.handle_for(
                    &tid,
                    Some(g),
                    make_ev(24, "thread.metadata-updated", activated)
                ),
                "{label}: metadata-updated activating codex_pt with Gamma must signal redraw"
            );
            let final_state = e.thread(&tid).unwrap_or_else(|| panic!("final"));
            let final_open = ThreadRecord::resolve(&empty_shell, Some(final_state), &tid)
                .unwrap_or_else(|| panic!("final open"));
            let goal = final_open.goal().unwrap_or_else(|| panic!("Gamma goal"));
            assert_eq!(goal.objective, "Gamma");
            assert_eq!(goal.status, GoalStatus::Active);
            settle(&e, &tid).await;
            drop(e);

            // Reopen after Codex activation persists Gamma and never old Beta.
            let peeked_after = peek(&path, "env", Some(&tid))
                .await
                .thread
                .unwrap_or_else(|| panic!("peeked after"));
            assert_eq!(peeked_after.sequence, Some(24));
            assert_eq!(
                peeked_after.goal().map(|x| x.objective.as_str()),
                Some("Gamma")
            );
        }
    }

    /// Background `subagent.updated` / `Snapshot` updates reduce live subagents synchronously
    /// without holding full transcripts, survive cold restart from SQLite (`opened_at == 0`),
    /// expose remote children without waiting on async SQLite commit, clean up on terminal
    /// status or rollback, and stay isolated per environment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn background_subagents_reduce_without_held_seed_across_restart_and_isolate_environments()
    {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let path = dir.path().join("subagents.sqlite3");
        let rt = tokio::runtime::Handle::current();

        let subagent_event = |seq: i64,
                              parent: &str,
                              task_id: &str,
                              child: Option<&str>,
                              remote: Option<(&str, &str)>,
                              status: &str|
         -> Item {
            let remote_child = remote
                .map(|(env, tid)| json!({ "environmentId": env, "threadId": tid, "label": "remote" }))
                .unwrap_or(Value::Null);
            from_json(json!({
                "kind": "event",
                "sequence": seq,
                "event": {
                    "type": "subagent.updated",
                    "id": format!("ev-{seq}"),
                    "threadId": parent,
                    "occurredAt": "2026-12-16T12:00:00Z",
                    "payload": {
                        "id": task_id,
                        "threadId": parent,
                        "runId": "run-1",
                        "parentNodeId": "node-1",
                        "origin": "provider_native",
                        "createdBy": "agent",
                        "driver": "codex",
                        "providerInstanceId": "codex",
                        "childThreadId": child,
                        "remoteChild": remote_child,
                        "prompt": "work",
                        "status": status,
                        "updatedAt": "2026-12-16T12:00:00Z"
                    }
                }
            }))
            .unwrap_or_else(|e| panic!("subagent event: {e}"))
        };

        let mut env_a = Engine::open(&path, "env-a", connection(&rt), Settings::default())
            .await
            .unwrap_or_else(|e| panic!("open env-a: {e}"));
        let mut env_b = Engine::open(&path, "env-b", connection(&rt), Settings::default())
            .await
            .unwrap_or_else(|e| panic!("open env-b: {e}"));

        // Background parent is NOT held (`thread("parent-1")` is None, `opened_at == 0`).
        let (held_changed, live_changed) = env_a.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(
                1,
                "parent-1",
                "task-local",
                Some("child-1"),
                None,
                "running",
            ),
        );
        assert!(!held_changed, "background parent is not held in memory");
        assert!(live_changed, "new live local subagent must signal change");
        assert!(
            env_a.thread("parent-1").is_none(),
            "full transcript must not be loaded into held"
        );
        assert!(
            env_a.has_live_subagents("parent-1"),
            "env-a tracks live subagent synchronously"
        );
        assert!(
            !env_b.has_live_subagents("parent-1"),
            "env-b must be isolated from env-a even for the same thread id"
        );

        // Remote delegate is discoverable synchronously without calling flush() on SQLite.
        let (_, remote_changed) = env_a.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(
                2,
                "parent-1",
                "task-remote",
                None,
                Some(("env-remote", "remote-child-1")),
                "running",
            ),
        );
        assert!(remote_changed, "live remote subagent must signal change");
        let remotes = env_a.live_remote_children();
        assert_eq!(
            remotes.len(),
            1,
            "remote child discovered immediately without racing SQLite commit"
        );
        assert_eq!(
            remotes[0].thread_id, "remote-child-1",
            "remote child id matches"
        );
        assert!(
            env_b.live_remote_children().is_empty(),
            "env-b sees no remote children from env-a"
        );

        // Environment B writes its own different subagent under the same thread id.
        let (_, b_changed) = env_b.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(1, "parent-1", "task-b", Some("child-b"), None, "running"),
        );
        assert!(b_changed, "env-b tracks its own subagent");

        // Flush and simulate a cold restart on the same SQLite file with opened_at == 0.
        settle(&env_a, "parent-1").await;
        settle(&env_b, "parent-1").await;
        drop(env_a);
        drop(env_b);

        let mut cold_a = Engine::open(&path, "env-a", connection(&rt), Settings::default())
            .await
            .unwrap_or_else(|e| panic!("reopen env-a: {e}"));
        assert!(
            cold_a.thread("parent-1").is_none(),
            "cold restart does not retain transcript in memory"
        );
        assert_eq!(
            cold_a.index.get("parent-1").map(|ix| ix.opened_at),
            Some(0),
            "background parent stays opened_at == 0"
        );
        let seeded_ids: HashSet<&str> = cold_a
            .live_subagents("parent-1")
            .map(|r| r.id.as_str())
            .collect();
        assert!(
            seeded_ids.contains("task-local")
                && seeded_ids.contains("task-remote")
                && !seeded_ids.contains("task-b"),
            "cold restart seeds only env-a's live subagents from SQLite: {seeded_ids:?}"
        );

        // Watched parent subscribes in background without touching opened_at or held.
        assert!(
            cold_a.set_watched_parents(HashSet::from(["parent-1".to_owned()])),
            "watched_parents records cold parent"
        );
        assert!(
            cold_a.is_subscribed("parent-1"),
            "watched parent is subscribed in background"
        );
        assert!(
            cold_a.thread("parent-1").is_none(),
            "watching parent does not load full transcript"
        );

        // Terminal cleanup removes both subagents and frees the parent entry completely.
        let (_, term_local) = cold_a.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(
                3,
                "parent-1",
                "task-local",
                Some("child-1"),
                None,
                "completed",
            ),
        );
        assert!(term_local, "completing live local subagent signals change");
        let (_, term_remote) = cold_a.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(
                4,
                "parent-1",
                "task-remote",
                None,
                Some(("env-remote", "remote-child-1")),
                "completed",
            ),
        );
        assert!(
            term_remote,
            "completing live remote subagent signals change"
        );
        assert!(
            !cold_a.has_live_subagents("parent-1"),
            "terminal cleanup removes parent from live_subagents"
        );
        assert!(
            cold_a.live_remote_children().is_empty(),
            "terminal cleanup clears remote delegate demand"
        );
        // Repeating a terminal event must not signal a spurious change.
        let (_, repeat_term) = cold_a.handle_for_subagents(
            "parent-1",
            None,
            subagent_event(
                5,
                "parent-1",
                "task-local",
                Some("child-1"),
                None,
                "completed",
            ),
        );
        assert!(!repeat_term, "repeated terminal event is a no-op");
    }
}
