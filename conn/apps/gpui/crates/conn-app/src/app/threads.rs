//! Thread state. One `conn_cache::Engine` per environment owns the device rows, the kept set,
//! catch-up and the threads in memory; the app opens and closes threads in it and draws what it
//! holds. Without an engine (tests, the demo, or a device database that would not open) the
//! open threads are subscribed plainly and held in `local`.

mod history;
#[cfg(test)]
mod history_tests;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use conn_cache::{Engine, Pending, Settings};
use conn_client::Connection;
use conn_state::{ThreadState, ThreadStreamItem};
use gpui_kit::Context;

use super::ConnMacApp;
use crate::chat::{ThreadOutline, TocEntry};

/// One environment's read of its stored remote subagents at work.
pub(super) type RemoteChildrenQuery = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Vec<conn_cache::RemoteChildWork>, String>> + Send>,
>;

/// How long shell changes settle before the kept sets are brought in line.
const KEPT_DELAY: Duration = Duration::from_millis(300);

/// Turns every live thread keeps on the device before it is opened (Desktop only; iOS keeps
/// the stream's window).
pub(crate) const READY_TURNS: usize = 10;

/// Maximum concurrent cold unsettled top-level parents probed for live native subagents at once.
const MAX_COLD_AGENT_PARENT_PROBES: usize = 8;

/// Parents whose streams the sidebar needs: `active` parents stay subscribed while live;
/// `cold_probes` are unsettled top-level parents checked once until `Synchronized`;
/// `already_settled` are cold inactive parents already subscribed and synchronized with no
/// live subagents, which can be stamped immediately without consuming a cold probe slot.
struct SidebarAgentParentsPlan {
    active: Vec<String>,
    cold_probes: Vec<String>,
    live_cold_keys: HashSet<(String, String)>,
    already_settled: Vec<((String, String), String)>,
}

fn cold_parent_stamp(parent_updated: &str, child_count: usize, max_child_updated: &str) -> String {
    format!("{parent_updated}|{child_count}|{max_child_updated}")
}

struct Slot {
    engine: Engine,
    /// Tells a reply for a replaced engine from one for this engine.
    generation: u64,
}

/// How an open thread gets its stream.
enum Opened {
    Engine(u64),
    Plain(Connection),
}

#[derive(Default)]
pub(super) struct Threads {
    history: history::History,
    /// The device database every engine shares; `None` keeps no engine.
    db: Option<PathBuf>,
    /// Whether legacy `offline-v1` cleanup has already been checked for `db`.
    legacy_offline_checked: bool,
    engines: HashMap<String, Slot>,
    generation: u64,
    /// Threads no engine holds.
    local: HashMap<String, ThreadState>,
    /// The Tasks panel's agent thread, held by a plain stream of an environment other than the
    /// one its id resolves to (a same-id thread lists on the primary environment): keyed by
    /// environment and id so the two never share rows.
    scoped_local: HashMap<(String, String), ThreadState>,
    /// The threads open now (the selected one and the children asking for approval), by
    /// environment and id.
    open: HashMap<(String, String), Opened>,
    /// Linked environments whose live shell has synchronized since they connected.
    synced: HashSet<String>,
    kept_scheduled: bool,
    /// When the earliest pending wake for a thread that stopped working is set to fire.
    kept_due: Option<Instant>,
    /// The current event batch changed a thread's live subagents.
    pub(super) subagents_changed: bool,
    /// A cold parent probe settled with no live local subagents and can be released.
    pub(super) probe_settled: bool,
    /// Cold unsettled top-level parents already synchronized at their current shell stamp with no
    /// live local subagents, keyed by `(env, thread_id)`. Cleared on reconnect/snapshot and pruned
    /// to current unsettled parents so historical parents never retain streams or transcripts.
    checked_agent_parents: HashMap<(String, String), String>,
    /// Plain-connection cold parent probes (no `Engine`), so closing one releases `local`.
    cold_plain_probes: HashSet<(String, String)>,
    /// Engines being opened off the main thread, by environment, with the generation each will
    /// get; a stop or a newer start makes the opened engine stale.
    opening: HashMap<String, u64>,
    /// Distinguish two device reads of the same thread across a rapid switch.
    reads: HashMap<(String, String), u64>,
    /// Full prompt markers are requested only when using the minimap.
    outlines: HashMap<(String, String), (String, Arc<ThreadOutline>)>,
    outline_loading: HashSet<(String, String)>,
    /// A launched thread's first projection, drawn until its stream sends one.
    launched: Option<(
        String,
        conn_contract::OrchestrationV2ThreadProjection,
        Option<i64>,
    )>,
    /// Pre-reduced state for `launched` so `ConnMacApp::thread()` never flashes an empty
    /// loading screen while `finish_open` reads the local SQLite cache asynchronously.
    launched_state: Option<ThreadState>,
}

impl Threads {
    /// Keeps the device database path for primary and linked engines, independent of whether a
    /// startup server is already connected. Disk I/O (including legacy `offline-v1` cleanup)
    /// waits until an engine actually starts.
    pub(super) fn new(db: Option<PathBuf>) -> Self {
        Self {
            db,
            ..Self::default()
        }
    }

    /// Resolves the device database path from the session store path unless demo mode disables
    /// live disk caching.
    pub(super) fn resolve_device_db_from(
        demo_mode: bool,
        session_path: Option<PathBuf>,
    ) -> Option<PathBuf> {
        if demo_mode {
            return None;
        }
        session_path.and_then(|p| p.parent().map(|dir| dir.join("threads.sqlite3")))
    }

    /// Where the device database lives under the app's support folder, whether or not a server
    /// was configured at launch: both the thread cache and the outbox share this file. Demo runs
    /// and unit tests without `CONN_GPUI_CONFIG_DIR` keep none so they never touch live data.
    pub(super) fn device_db() -> Option<PathBuf> {
        if cfg!(test) && std::env::var_os("CONN_GPUI_CONFIG_DIR").is_none() {
            return None;
        }
        Self::resolve_device_db_from(
            crate::live::demo_mode_enabled(),
            conn_desktop::orbit::OrbitSessionStore::default_path(),
        )
    }

    /// Returns the device database path when caching is enabled and lazily removes any legacy
    /// `offline-v1` folder once on first engine start.
    fn prepare_db(&mut self) -> Option<PathBuf> {
        let db = self.db.clone()?;
        if !self.legacy_offline_checked {
            self.legacy_offline_checked = true;
            if let Some(old) = db.parent().map(|dir| dir.join("offline-v1"))
                && old.exists()
            {
                crate::live::RT.spawn_blocking(move || {
                    if let Err(err) = std::fs::remove_dir_all(&old) {
                        eprintln!("old offline folder: {err}");
                    }
                });
            }
        }
        Some(db)
    }

    /// Ends every engine and plain subscription, keeping where the database lives.
    pub(super) fn reset(&mut self) {
        *self = Self {
            db: self.db.take(),
            legacy_offline_checked: self.legacy_offline_checked,
            generation: self.generation,
            // The next chat sync parks the old reading position under its original server.
            history: std::mem::take(&mut self.history),
            ..Self::default()
        };
    }

    #[cfg(test)]
    pub(super) fn db_path_for_test(&self) -> Option<&std::path::Path> {
        self.db.as_deref()
    }
}

/// Opens `env`'s engine on the device database. `None` (logged) when it will not open.
async fn open_engine(path: PathBuf, env: String, connection: Connection) -> Option<Engine> {
    if let Some(dir) = path.parent()
        && let Err(err) = std::fs::create_dir_all(dir)
    {
        eprintln!("thread database folder: {err}");
        return None;
    }
    // Every working thread and every question stays current on the device, whether or not
    // the user opened it; only idle threads share the background cap. Each live thread keeps
    // its latest turns on the device before it is opened, so switching draws them at once.
    let settings = Settings {
        cover_active: true,
        ready_turns: Some(READY_TURNS),
        ..Settings::default()
    };
    Engine::open(&path, &env, connection, settings)
        .await
        .inspect_err(|err| eprintln!("thread database: {err}"))
        .ok()
}

impl ConnMacApp {
    /// The environment a thread's state is kept under: its linked environment, else the
    /// primary server.
    pub(super) fn thread_env(&self, thread: &str) -> Option<&str> {
        self.linked_environment_of_thread(thread)
            .or(self.server_url.as_deref())
    }

    /// The thread as the chat draws it, when it is in memory.
    pub(crate) fn thread(&self, id: &str) -> Option<&ThreadState> {
        let engine_state = self
            .thread_env(id)
            .and_then(|env| self.threads.engines.get(env))
            .and_then(|slot| slot.engine.thread(id));
        if let Some(state) = engine_state {
            if !state.entries.is_empty() || state.sequence.is_some() {
                return Some(state);
            }
            if let Some(launched) = self
                .threads
                .launched_state
                .as_ref()
                .filter(|s| s.thread_id == id)
            {
                return Some(launched);
            }
            return Some(state);
        }
        self.threads
            .launched_state
            .as_ref()
            .filter(|s| s.thread_id == id)
            .or_else(|| self.threads.local.get(id))
    }

    /// `id` as `env`'s stream holds it, whatever environment the id alone resolves to. The
    /// Tasks panel's agent page reads its thread this way, so a same-id thread of another
    /// environment never shows in its place.
    pub(super) fn thread_in(&self, env: &str, id: &str) -> Option<&ThreadState> {
        if self.thread_env(id) == Some(env) {
            return self.thread(id);
        }
        self.threads
            .engines
            .get(env)
            .and_then(|slot| slot.engine.thread(id))
            .or_else(|| {
                self.threads
                    .scoped_local
                    .get(&(env.to_owned(), id.to_owned()))
            })
    }

    /// Whether a plain stream item of `id` from `env` belongs in [`Threads::scoped_local`]: it is
    /// the agent page's thread and its id resolves to another environment.
    fn plain_item_is_scoped(&self, env: Option<&str>, id: &str) -> bool {
        env.is_some_and(|env| {
            self.task_agent_key()
                .is_some_and(|(agent_env, agent_id)| agent_env == env && agent_id == id)
                && self.thread_env(id) != Some(env)
        })
    }

    /// Where a thread in memory got its first rows: `device` or `server`.
    pub(super) fn thread_source(&self, id: &str) -> Option<&'static str> {
        self.thread_env(id)
            .and_then(|env| self.threads.engines.get(env))
            .and_then(|slot| slot.engine.source(id))
    }

    pub(super) fn thread_mut(&mut self, id: &str) -> Option<&mut ThreadState> {
        let env = self.thread_env(id).map(str::to_owned);
        match env.and_then(|env| self.threads.engines.get_mut(&env)) {
            Some(slot) if slot.engine.thread(id).is_some() => slot.engine.thread_mut(id),
            _ => self.threads.local.get_mut(id),
        }
    }

    /// Holds a thread no engine owns (the automation fixture, tests).
    #[cfg(any(test, feature = "automation", feature = "badge-bench"))]
    pub(super) fn insert_local_thread(&mut self, id: String, state: ThreadState) {
        self.threads.local.insert(id, state);
    }

    /// Starts the engine of `env` on its connection, replacing an earlier one. Every engine
    /// opens off the main thread, while the connection's shell is already on its way: the saved
    /// list draws only if the server's shell has not arrived first, and the primary's threads
    /// open from the engine once it is there.
    pub(super) fn start_engine(
        &mut self,
        env: &str,
        connection: Connection,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((path, generation)) = self.begin_engine(env) else {
            return;
        };
        let env = env.to_owned();
        let started = Instant::now();
        let task = crate::live::RT.spawn(open_engine(path, env.clone(), connection));
        cx.spawn(async move |this, cx| {
            let opened = task.await.ok().flatten();
            let _ = this.update(cx, |app, cx| {
                app.engine_opened(&env, generation, opened, started.elapsed(), cx);
            });
        })
        .detach();
    }

    /// Stops `env`'s engine and readies the next one's open: returns the device database and
    /// the generation the engine will get. `None` keeps no engine (no device database).
    fn begin_engine(&mut self, env: &str) -> Option<(PathBuf, u64)> {
        self.stop_engine(env);
        let path = self.threads.prepare_db()?;
        self.threads.generation = self.threads.generation.wrapping_add(1);
        let generation = self.threads.generation;
        self.threads.opening.insert(env.to_owned(), generation);
        Some((path, generation))
    }

    /// `env`'s engine opened (`None`: it would not). A stop or a newer start since makes it
    /// stale. The primary one draws the saved list unless the server's shell came first, and
    /// saves a shell that already synchronized.
    fn engine_opened(
        &mut self,
        env: &str,
        generation: u64,
        opened: Option<Engine>,
        took: Duration,
        cx: &mut Context<'_, Self>,
    ) {
        if self.threads.opening.get(env) != Some(&generation) {
            return;
        }
        self.threads.opening.remove(env);
        let primary = self.server_url.as_deref() == Some(env);
        if primary {
            self.note_primary_engine_open(took, opened.is_some());
        }
        if let Some(engine) = opened {
            self.insert_engine(env, Slot { engine, generation }, cx);
            if primary {
                self.save_primary_shell(false);
            }
        }
        // Open threads of this environment move from their plain stream to the engine; the
        // primary's open only now.
        self.sync_open_threads(cx);
    }

    /// [`Self::start_engine`], waiting for the open: for tests that use the engine at once.
    #[cfg(test)]
    pub(crate) fn start_engine_now_for_test(
        &mut self,
        env: &str,
        connection: Connection,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((path, generation)) = self.begin_engine(env) else {
            return;
        };
        let opened = crate::live::RT.block_on(open_engine(path, env.to_owned(), connection));
        self.engine_opened(env, generation, opened, Duration::ZERO, cx);
    }

    fn insert_engine(&mut self, env: &str, slot: Slot, cx: &mut Context<'_, Self>) {
        let seeded_live = slot.engine.has_any_live_subagents();
        self.threads.engines.insert(env.to_owned(), slot);
        if self.server_url.as_deref() == Some(env) {
            self.draw_saved_shell(env, cx);
        }
        self.schedule_kept(cx);
        if seeded_live {
            self.schedule_work_demand(cx);
            if self.layout.sidebar_open {
                cx.notify();
            }
        }
    }

    /// Draws the primary thread list saved on the device (not synchronized) until the server's
    /// shell replaces it.
    fn draw_saved_shell(&mut self, env: &str, cx: &mut Context<'_, Self>) {
        if self.shell.synchronized || self.shell.sequence.is_some() {
            return;
        }
        let Some(saved) = self
            .threads
            .engines
            .get_mut(env)
            .and_then(|slot| slot.engine.take_saved_shell())
        else {
            return;
        };
        let threads_changed = saved
            .threads
            .iter()
            .chain(&saved.archived_threads)
            .map(|t| t.id.clone())
            .collect();
        // Linked shells may have merged into the empty list while the engine opened: the saved
        // list holds none of their rows, so their merge record must not strip its own.
        self.linked.forget_merged();
        self.shell = saved;
        self.reapply_hub_filings();
        self.pending_shell = Some(conn_state::ShellChange {
            projects_changed: true,
            threads_changed,
            snapshot_required: false,
        });
        conn_client::perf::shell_cached();
        self.settle_shell(cx);
        // Drawn now, however long the server takes.
        cx.notify();
    }

    /// Saves the primary environment's own thread list on the device for the next launch, when
    /// it changed and the engine's interval passed, or at once when `now`. Only a synchronized
    /// list is saved. With `now` the future resolves once it is written (for quitting).
    pub(super) fn save_primary_shell(
        &mut self,
        now: bool,
    ) -> Option<impl std::future::Future<Output = ()> + Send + 'static + use<>> {
        // After an update handover the new copy owns the device's shells; a guest writes none.
        if !self.shell.synchronized || !crate::handover::saves_allowed() {
            return None;
        }
        let slot = self
            .server_url
            .as_deref()
            .and_then(|env| self.threads.engines.get_mut(env))?;
        if !slot.engine.shell_save_due(self.shell.sequence, now) {
            return None;
        }
        let mut own = self.shell.clone();
        self.linked.origins().strip_from(&mut own);
        slot.engine.save_shell(own);
        now.then(|| slot.engine.flush())
    }

    /// Drops the engine of an environment whose connection went away. Its rows stay on the
    /// device for the next connection.
    pub(super) fn stop_engine(&mut self, env: &str) {
        self.threads.engines.remove(env);
        self.threads.opening.remove(env);
        self.threads.reads.retain(|(owner, _), _| owner != env);
        self.threads.synced.remove(env);
        self.clear_checked_agent_parents_for(env);
        self.threads
            .cold_plain_probes
            .retain(|(owner, _)| owner != env);
        self.threads
            .open
            .retain(|(owner, _), opened| owner != env || matches!(opened, Opened::Plain(_)));
    }

    /// Clears cold-parent probe stamps for `env` so a reconnect or fresh shell snapshot re-checks
    /// unsettled parents once.
    pub(super) fn clear_checked_agent_parents_for(&mut self, env: &str) {
        self.threads
            .checked_agent_parents
            .retain(|(owner, _), _| owner != env);
    }

    /// Current subagent records of `id`: from its held transcript when in memory, else from its
    /// owning environment engine's lightweight live-subagent index.
    pub(super) fn thread_subagents(&self, id: &str) -> Vec<&conn_state::SubagentRecord> {
        if let Some(thread) = self.thread(id) {
            return thread.current_subagents().collect();
        }
        self.thread_env(id)
            .and_then(|env| self.threads.engines.get(env))
            .map(|slot| slot.engine.live_subagents(id).collect())
            .unwrap_or_default()
    }

    fn thread_has_live_subagent(&self, id: &str) -> bool {
        self.thread_subagents(id).into_iter().any(|r| r.live())
    }

    fn thread_is_synchronized(&self, id: &str) -> bool {
        if let Some(slot) = self
            .thread_env(id)
            .and_then(|env| self.threads.engines.get(env))
        {
            return slot.engine.is_synchronized(id);
        }
        self.threads
            .local
            .get(id)
            .is_some_and(|thread| thread.synchronized)
    }

    /// Whether `id` currently has an active stream subscription in `env` that has already
    /// received `Synchronized`, so placing it into `cold_probes` would not trigger another
    /// `Synchronized` item.
    fn thread_subscribed_and_synchronized(&self, env: &str, id: &str) -> bool {
        if let Some(slot) = self.threads.engines.get(env) {
            slot.engine.is_subscribed(id) && slot.engine.is_synchronized(id)
        } else {
            self.threads
                .open
                .contains_key(&(env.to_owned(), id.to_owned()))
                && self
                    .threads
                    .local
                    .get(id)
                    .is_some_and(|thread| thread.synchronized)
        }
    }

    /// Computes the cold-parent stamp for `id` if it is an unsettled top-level parent of at least
    /// one native child that relies on the parent's subagent record.
    fn cold_parent_stamp_for(&self, id: &str) -> Option<(String, String)> {
        use conn_state::thread_details::ThreadAgentState;

        let thread = self.shell.find_thread(id)?;
        if thread.deleted_at.is_some()
            || thread.archived_at.is_some()
            || thread.settled_at.is_some()
            || self.shell.agent_parent_id(thread).is_some()
        {
            return None;
        }
        let mut count = 0usize;
        let mut max_child_updated = "";
        for child in self.shell.every_thread() {
            if child.deleted_at.is_none()
                && child.archived_at.is_none()
                && ThreadAgentState::needs_parent_record(child)
                && self.shell.agent_parent_id(child) == Some(id)
            {
                count += 1;
                if child.updated_at.as_str() > max_child_updated {
                    max_child_updated = child.updated_at.as_str();
                }
            }
        }
        if count == 0 {
            return None;
        }
        let env = self.thread_env(id)?.to_owned();
        Some((
            env,
            cold_parent_stamp(&thread.updated_at, count, max_child_updated),
        ))
    }

    fn note_cold_parent_settled(&mut self, env: Option<&str>, id: &str) {
        if self.thread_has_live_subagent(id) {
            return;
        }
        let Some((owner, stamp)) = self.cold_parent_stamp_for(id) else {
            return;
        };
        if env.is_some_and(|actual| actual != owner.as_str()) {
            return;
        }
        let key = (owner, id.to_owned());
        if self.threads.checked_agent_parents.get(&key) != Some(&stamp) {
            self.threads.checked_agent_parents.insert(key, stamp);
            self.threads.probe_settled = true;
        }
    }

    /// The one event path for every environment's thread streams.
    pub(super) fn apply_thread_item(
        &mut self,
        env: Option<&str>,
        id: &str,
        generation: Option<u64>,
        item: ThreadStreamItem,
    ) {
        let live_sync = matches!(item, ThreadStreamItem::Synchronized(_));
        let is_snapshot = matches!(item, ThreadStreamItem::Snapshot(_));
        let touches_sub = conn_state::touches_subagents(&item);
        let current_gen = self.is_current_thread_generation(env, id, generation);
        let owner_matches =
            env.is_none() || self.thread_env(id) == env || self.shell.find_thread(id).is_none();
        let live_subagents_changed =
            if let Some(slot) = env.and_then(|env| self.threads.engines.get_mut(env)) {
                let (_held_changed, live_changed) =
                    slot.engine.handle_for_subagents(id, generation, item);
                live_changed
            } else {
                let scoped = self
                    .plain_item_is_scoped(env, id)
                    .then(|| (env.unwrap_or_default().to_owned(), id.to_owned()));
                let before: Option<HashMap<String, conn_state::SubagentRecord>> =
                    touches_sub.then(|| {
                        match &scoped {
                            Some(key) => self.threads.scoped_local.get(key),
                            None => self.threads.local.get(id),
                        }
                        .map(|state| {
                            state
                                .current_subagents()
                                .filter(|r| r.live())
                                .map(|r| (r.id.clone(), r.clone()))
                                .collect()
                        })
                        .unwrap_or_default()
                    });
                let state = match scoped {
                    Some(key) => self
                        .threads
                        .scoped_local
                        .entry(key)
                        .or_insert_with(|| ThreadState::new(id)),
                    None => self
                        .threads
                        .local
                        .entry(id.to_owned())
                        .or_insert_with(|| ThreadState::new(id)),
                };
                state.apply(item);
                before.is_some_and(|before| {
                    let after: HashMap<String, conn_state::SubagentRecord> = state
                        .current_subagents()
                        .filter(|r| r.live())
                        .map(|r| (r.id.clone(), r.clone()))
                        .collect();
                    before != after
                })
            };
        if live_subagents_changed && owner_matches {
            self.threads.subagents_changed = true;
            if let Some(env_key) = env.or(self.server_url.as_deref()) {
                self.threads
                    .checked_agent_parents
                    .remove(&(env_key.to_owned(), id.to_owned()));
            }
            if !self.thread_has_live_subagent(id) && self.thread_is_synchronized(id) {
                self.note_cold_parent_settled(env, id);
            }
        }
        if live_sync && current_gen && owner_matches {
            self.note_cold_parent_settled(env, id);
        }
        if current_gen && (live_sync || is_snapshot) {
            self.note_thread_stream_progress(env, id, is_snapshot);
        }
        if self.opened_before_shell(id) && self.thread(id).is_some_and(|thread| thread.deleted) {
            self.clear_stream_retry_for_thread(env, id);
            self.forget_unlisted_thread(env, id);
        }
        self.note_child_open(id, live_sync, "server");
    }

    /// Requests one read of the stored remote subagents still at work, for the work demand.
    /// Every engine shares the device database, so any running engine reads all environments'
    /// rows, a sleeping parent machine's included. The read runs on the client runtime.
    pub(super) fn remote_children_queries(&self) -> Vec<RemoteChildrenQuery> {
        self.threads
            .engines
            .values()
            .take(1)
            .map(|slot| {
                let query = slot.engine.active_remote_children();
                Box::pin(async move { query.await.map_err(|e| e.to_string()) })
                    as RemoteChildrenQuery
            })
            .collect()
    }

    /// The remote subagents still at work in memory (held transcripts and background engine
    /// live-subagent indices): what a stream just told, without racing the async SQLite commit.
    pub(super) fn held_remote_children(&self) -> Vec<conn_cache::RemoteChildWork> {
        let mut found = Vec::new();
        let mut seen: HashSet<(String, String, String)> = HashSet::new();
        let mut push = |work: conn_cache::RemoteChildWork| {
            let key = (
                work.parent_thread_id.clone(),
                work.environment_id.clone(),
                work.thread_id.clone(),
            );
            if seen.insert(key) {
                found.push(work);
            }
        };
        for (env, slot) in &self.threads.engines {
            for work in slot.engine.live_remote_children() {
                if self
                    .thread_env(&work.parent_thread_id)
                    .is_none_or(|owner| owner == env.as_str())
                {
                    push(work);
                }
            }
            for (parent, state) in slot.engine.threads() {
                if self
                    .thread_env(parent)
                    .is_some_and(|owner| owner != env.as_str())
                {
                    continue;
                }
                for record in state.subagents.values().filter(|record| record.live()) {
                    if let Some((environment, thread)) = &record.remote_child {
                        push(conn_cache::RemoteChildWork {
                            parent_thread_id: parent.clone(),
                            environment_id: environment.clone(),
                            thread_id: thread.clone(),
                        });
                    }
                }
            }
        }
        for (parent, state) in &self.threads.local {
            for record in state.subagents.values().filter(|record| record.live()) {
                if let Some((environment, thread)) = &record.remote_child {
                    push(conn_cache::RemoteChildWork {
                        parent_thread_id: parent.clone(),
                        environment_id: environment.clone(),
                        thread_id: thread.clone(),
                    });
                }
            }
        }
        found
    }

    pub(super) fn thread_stale(
        &mut self,
        env: Option<&str>,
        id: &str,
        generation: Option<u64>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(slot) = env.and_then(|env| self.threads.engines.get_mut(env)) {
            slot.engine.mark_stale_for(id, generation);
        } else {
            self.handle_plain_thread_stale(env, id, cx);
        }
    }

    pub(super) fn is_current_thread_generation(
        &self,
        env: Option<&str>,
        id: &str,
        generation: Option<u64>,
    ) -> bool {
        env.and_then(|env| self.threads.engines.get(env))
            .is_none_or(|slot| slot.engine.is_current_generation(id, generation))
    }

    /// Drops a thread the server refused as missing/deleted so neither the cache nor the
    /// transport driver retries it on future reconnects.
    pub(super) fn forget_missing_thread(
        &mut self,
        env: Option<&str>,
        id: &str,
        generation: Option<u64>,
    ) {
        self.forget_unlisted_thread(env, id);
        self.ended_threads.remove(id);
        if let Some(slot) = env.and_then(|env| self.threads.engines.get_mut(env)) {
            slot.engine.forget_missing(id, generation);
            return;
        }
        if self.plain_item_is_scoped(env, id) {
            self.threads
                .scoped_local
                .remove(&(env.unwrap_or_default().to_owned(), id.to_owned()));
        } else {
            self.threads.local.remove(id);
        }
        if let Some(env) = env
            && let Some(Opened::Plain(connection)) =
                self.threads.open.remove(&(env.to_owned(), id.to_owned()))
        {
            connection.unsubscribe_thread(id);
        }
    }

    /// Whether the thread is current without opening it: open, or in memory or stored on the
    /// device by its engine, which keeps its stream.
    pub(super) fn thread_current(&self, id: &str) -> bool {
        self.threads.open.keys().any(|(_, open)| open == id)
            || self
                .thread_env(id)
                .and_then(|env| self.threads.engines.get(env))
                .is_some_and(|slot| slot.engine.thread(id).is_some() || slot.engine.stored(id))
    }

    /// Keeps threads in an engine on `db` for the primary connection, as the live app does.
    #[cfg(test)]
    pub(crate) fn use_engine_for_test(&mut self, db: &std::path::Path, cx: &mut Context<'_, Self>) {
        self.threads.db = Some(db.to_owned());
        if let (Some(env), Some(connection)) = (self.server_url.clone(), self.connection.clone()) {
            self.start_engine_now_for_test(&env, connection, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn thread_open_for_test(&self, id: &str) -> bool {
        self.threads.open.keys().any(|(_, open)| open == id)
    }

    #[cfg(test)]
    pub(crate) fn thread_subscribed_for_test(&self, id: &str) -> bool {
        self.thread_open_for_test(id)
            || self
                .thread_env(id)
                .and_then(|env| self.threads.engines.get(env))
                .is_some_and(|slot| slot.engine.is_subscribed(id))
    }

    #[cfg(test)]
    pub(crate) fn held_remote_children_for_test(&self) -> Vec<conn_cache::RemoteChildWork> {
        self.held_remote_children()
    }

    #[cfg(test)]
    pub(crate) fn start_linked_engine_for_test(
        &mut self,
        env: &str,
        db: &std::path::Path,
        cx: &mut Context<'_, Self>,
    ) {
        let config = conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:9/")
                .unwrap_or_else(|e| panic!("server URL: {e}")),
            credential: conn_client::Credential::Bearer("test".into()),
        };
        let (connection, _events) =
            conn_client::Connection::start(config, crate::live::RT.handle());
        let engine = crate::live::RT
            .block_on(open_engine(db.to_owned(), env.to_owned(), connection))
            .unwrap_or_else(|| panic!("open linked engine for {env}"));
        self.threads.generation = self.threads.generation.wrapping_add(1);
        let generation = self.threads.generation;
        self.insert_engine(env, Slot { engine, generation }, cx);
    }

    #[cfg(test)]
    pub(crate) fn apply_env_thread_item_for_test(
        &mut self,
        env: &str,
        id: &str,
        item: ThreadStreamItem,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_thread_item(Some(env), id, None, item);
        self.finish_event_batch(false, cx);
    }

    #[cfg(test)]
    pub(crate) fn flush_primary_engine_for_test(&self) {
        if let Some(slot) = self
            .server_url
            .as_deref()
            .and_then(|env| self.threads.engines.get(env))
        {
            crate::live::RT.block_on(slot.engine.flush());
        }
    }

    #[cfg(test)]
    pub(super) fn flush_engine_for_test(&self, env: &str) {
        if let Some(slot) = self.threads.engines.get(env) {
            crate::live::RT.block_on(slot.engine.flush());
        }
    }

    #[cfg(test)]
    pub(crate) fn has_engine_for_test(&self, env: &str) -> bool {
        self.threads.engines.contains_key(env)
    }

    #[cfg(test)]
    pub(super) fn has_opening_engine_for_test(&self, env: &str) -> bool {
        self.threads.opening.contains_key(env)
    }

    #[cfg(test)]
    pub(crate) fn engine_stored_for_test(&self, env: &str, id: &str) -> bool {
        self.threads
            .engines
            .get(env)
            .is_some_and(|slot| slot.engine.stored(id))
    }

    #[cfg(test)]
    pub(crate) fn primary_engine_stored_for_test(&self, id: &str) -> bool {
        self.server_url
            .as_deref()
            .is_some_and(|env| self.engine_stored_for_test(env, id))
    }

    /// Test helper: the device database a launch with `CONN_GPUI_CONFIG_DIR=<config_dir>`
    /// uses, resolved as the app does (`None` in demo mode). Tests pass the directory rather
    /// than set the variable, which would move every parallel test's stores.
    #[cfg(test)]
    pub(crate) fn device_db_in_config_dir_for_test(
        config_dir: &std::path::Path,
    ) -> Option<PathBuf> {
        Threads::resolve_device_db_from(
            crate::live::demo_mode_enabled(),
            Some(config_dir.join("orbit-sessions.json")),
        )
    }

    /// Test helper: `id` as `env`'s stream holds it ([`Self::thread_in`]).
    #[cfg(test)]
    pub(crate) fn thread_in_for_test(&self, env: &str, id: &str) -> Option<&ThreadState> {
        self.thread_in(env, id)
    }

    /// Test helper: whether `id` is open on `env`.
    #[cfg(test)]
    pub(crate) fn thread_open_in_env_for_test(&self, env: &str, id: &str) -> bool {
        self.is_thread_open_in_env(env, id)
    }

    #[cfg(test)]
    pub(crate) fn device_db_for_test(&self) -> Option<&std::path::Path> {
        self.device_db_path()
    }

    /// Where the device's thread database lives, if it has one.
    pub(super) fn device_db_path(&self) -> Option<&std::path::Path> {
        self.threads.db.as_deref()
    }

    /// Whether the app keeps the stream the server ended, so it asks again once the shell
    /// lists the thread.
    pub(super) fn keeps_stream(&self, id: &str) -> bool {
        self.threads.open.keys().any(|(_, open)| open == id)
            || self.thread(id).is_some()
            || self
                .thread_env(id)
                .and_then(|env| self.threads.engines.get(env))
                .is_some_and(|slot| slot.engine.is_subscribed(id))
    }

    /// Whether `env` currently runs a SQLite-backed thread cache engine.
    pub(super) fn has_engine_for_env(&self, env: &str) -> bool {
        self.threads.engines.contains_key(env)
    }

    /// Whether `id` is currently opened in `env` (selected, approval child, prefetch, or sidebar).
    pub(super) fn is_thread_open_in_env(&self, env: &str, id: &str) -> bool {
        self.threads
            .open
            .contains_key(&(env.to_owned(), id.to_owned()))
    }

    /// Requests a fresh authoritative snapshot for `id` on `env` (engine reset or plain refresh).
    pub(super) fn refresh_thread_in_env(&mut self, env: &str, id: &str) -> bool {
        if let Some(slot) = self.threads.engines.get_mut(env)
            && slot.engine.refresh_thread(id)
        {
            return true;
        }
        if let Some(connection) = self.connection_for_env(env) {
            connection.refresh_thread(id);
            return true;
        }
        false
    }

    /// Re-opens `id`'s stream on `env` after a non-not-found stream error. Plain fallback requests
    /// a fresh authoritative snapshot so any completion missed around the failure is healed.
    pub(super) fn resubscribe_thread_after_error(&mut self, env: &str, id: &str) {
        if let Some(slot) = self.threads.engines.get_mut(env) {
            slot.engine.resubscribe(id);
            return;
        }
        if let Some(connection) = self.connection_for_env(env) {
            connection.refresh_thread(id);
        }
    }

    /// Asks again for a stream the server ended.
    pub(super) fn resubscribe_thread(&mut self, id: &str) {
        let env = self.thread_env(id).map(str::to_owned);
        if let Some(slot) = env
            .as_ref()
            .and_then(|env| self.threads.engines.get_mut(env))
        {
            slot.engine.resubscribe(id);
            return;
        }
        if let Some(connection) = self.connection_for_thread(id) {
            connection.subscribe_thread(id);
        }
    }

    /// Streams the sidebar needs for native agents without runs, remote agents whose environment
    /// has not listed them yet, and bounded cold probes of unsettled top-level parents.
    fn sidebar_agent_parents_plan(&self) -> SidebarAgentParentsPlan {
        use conn_contract::OrchestrationV2PendingBackgroundTask as BackgroundTask;
        use conn_state::thread_details::ThreadAgentState;

        let mut needs_parent: HashMap<&str, (usize, &str)> = HashMap::new();
        for child in self.shell.every_thread() {
            if child.deleted_at.is_none()
                && child.archived_at.is_none()
                && ThreadAgentState::needs_parent_record(child)
                && let Some(parent_id) = self.shell.agent_parent_id(child)
            {
                needs_parent
                    .entry(parent_id)
                    .and_modify(|(count, max_updated)| {
                        *count += 1;
                        if child.updated_at.as_str() > *max_updated {
                            *max_updated = child.updated_at.as_str();
                        }
                    })
                    .or_insert((1, child.updated_at.as_str()));
            }
        }

        let mut active = Vec::new();
        let mut cold_candidates: Vec<(&str, String)> = Vec::new();
        let mut live_cold_keys = HashSet::new();
        let mut already_settled = Vec::new();
        for t in self.shell.every_thread() {
            if t.deleted_at.is_some() || t.archived_at.is_some() {
                continue;
            }
            let parent = self.shell.agent_parent_id(t);
            let is_live_shell =
                t.active_run_id.is_some() || conn_state::thread_details::shell_thread_live(t);
            let has_pending_subagent = t
                .pending_background_tasks
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(|tasks| {
                    tasks
                        .iter()
                        .any(|task| matches!(task, BackgroundTask::Subagent(_)))
                });
            if has_pending_subagent
                || (t.subagent_count.unwrap_or_default() > 0 && is_live_shell)
                || self.thread_has_live_subagent(&t.id)
            {
                active.push(t.id.clone());
                continue;
            }
            let Some(&(child_count, max_child_updated)) = needs_parent.get(t.id.as_str()) else {
                continue;
            };
            if is_live_shell
                || parent.is_some_and(|parent| {
                    ThreadAgentState::for_child_records(t, self.thread_subagents(parent)).is_live()
                })
            {
                active.push(t.id.clone());
                continue;
            }
            if parent.is_none()
                && t.settled_at.is_none()
                && let Some(env) = self.thread_env(&t.id)
            {
                let key = (env.to_owned(), t.id.clone());
                let stamp = cold_parent_stamp(&t.updated_at, child_count, max_child_updated);
                if self.threads.checked_agent_parents.get(&key) != Some(&stamp) {
                    if self.thread_subscribed_and_synchronized(env, &t.id) {
                        already_settled.push((key.clone(), stamp));
                    } else {
                        let sort_key = t.updated_at.as_str().max(max_child_updated);
                        cold_candidates.push((sort_key, t.id.clone()));
                    }
                }
                live_cold_keys.insert(key);
            }
        }
        cold_candidates.sort_by(|a, b| b.0.cmp(a.0).then_with(|| a.1.cmp(&b.1)));
        cold_candidates.truncate(MAX_COLD_AGENT_PARENT_PROBES);
        let cold_probes = cold_candidates.into_iter().map(|(_, id)| id).collect();
        SidebarAgentParentsPlan {
            active,
            cold_probes,
            live_cold_keys,
            already_settled,
        }
    }

    /// Opens what the screen shows (the selected thread, the children asking for approval) and
    /// the hovered thread being prefetched, watches sidebar agent parents in their engines without
    /// retaining full transcripts, and closes the rest.
    pub(super) fn sync_open_threads(&mut self, cx: &mut Context<'_, Self>) {
        let mut want: HashSet<(String, String)> = HashSet::new();
        let selected = self
            .layout
            .selected_thread_id
            .as_deref()
            .filter(|_| self.draft.is_none());
        for id in selected
            .into_iter()
            .chain(self.child_approvals.open_children())
            .chain(self.speculative.thread())
        {
            if let Some(env) = self.thread_env(id) {
                want.insert((env.to_owned(), id.to_owned()));
            }
        }
        // The Tasks panel's agent page opens its thread on its own environment, never on the
        // one its id alone resolves to.
        if let Some(key) = self.task_agent_key() {
            want.insert(key);
        }

        let plan = self.sidebar_agent_parents_plan();
        self.threads
            .checked_agent_parents
            .retain(|key, _| plan.live_cold_keys.contains(key));
        self.threads
            .checked_agent_parents
            .extend(plan.already_settled);
        let mut watched_by_env: HashMap<String, HashSet<String>> = HashMap::new();
        let mut next_cold_plain_probes: HashSet<(String, String)> = HashSet::new();
        for (id, is_cold_probe) in plan
            .active
            .into_iter()
            .map(|id| (id, false))
            .chain(plan.cold_probes.into_iter().map(|id| (id, true)))
        {
            let Some(env) = self.thread_env(&id).map(str::to_owned) else {
                continue;
            };
            if self.threads.engines.contains_key(&env) {
                watched_by_env.entry(env).or_default().insert(id);
            } else {
                let key = (env, id);
                if is_cold_probe && !want.contains(&key) {
                    next_cold_plain_probes.insert(key.clone());
                }
                want.insert(key);
            }
        }
        let mut watched_changed = false;
        for (env, slot) in &mut self.threads.engines {
            let parents = watched_by_env.remove(env).unwrap_or_default();
            watched_changed |= slot.engine.set_watched_parents(parents);
        }
        if watched_changed {
            self.schedule_kept(cx);
        }

        let current = |slot: Option<&Slot>, opened: &Opened| match opened {
            Opened::Engine(generation) => slot.is_some_and(|s| s.generation == *generation),
            Opened::Plain(_) => slot.is_none(),
        };
        let closing: Vec<(String, String)> = self
            .threads
            .open
            .iter()
            .filter(|(key, opened)| {
                !want.contains(*key) || !current(self.threads.engines.get(&key.0), opened)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in closing {
            self.threads.reads.remove(&key);
            match self.threads.open.remove(&key) {
                Some(Opened::Engine(generation)) => {
                    if let Some(slot) = self
                        .threads
                        .engines
                        .get_mut(&key.0)
                        .filter(|slot| slot.generation == generation)
                    {
                        slot.engine.close_thread(&key.1);
                    }
                }
                Some(Opened::Plain(connection)) => {
                    connection.unsubscribe_thread(&key.1);
                    self.threads.scoped_local.remove(&key);
                    if self.threads.cold_plain_probes.remove(&key)
                        && !self.thread_has_live_subagent(&key.1)
                    {
                        self.threads.local.remove(&key.1);
                    }
                }
                None => {}
            }
        }
        self.threads.cold_plain_probes = next_cold_plain_probes;
        for key in want {
            if self.threads.open.contains_key(&key) {
                continue;
            }
            if let Some(slot) = self.threads.engines.get_mut(&key.0) {
                let generation = slot.generation;
                if let Some(pending) = slot.engine.open_thread(&key.1) {
                    self.finish_open_later(key.clone(), generation, pending, cx);
                }
                self.threads.open.insert(key, Opened::Engine(generation));
            } else if self.server_url.as_ref() == Some(&key.0)
                && self.threads.opening.contains_key(&key.0)
            {
                // The primary engine opens in a moment and opens this thread from the device;
                // a plain stream now would only be replaced.
            } else if let Some(connection) = self.connection_for_env(&key.0) {
                if self.plain_item_is_scoped(Some(&key.0), &key.1) {
                    self.threads
                        .scoped_local
                        .entry(key.clone())
                        .or_insert_with(|| ThreadState::new(key.1.clone()));
                } else {
                    self.threads
                        .local
                        .entry(key.1.clone())
                        .or_insert_with(|| ThreadState::new(key.1.clone()));
                }
                connection.subscribe_thread(&key.1);
                self.threads.open.insert(key, Opened::Plain(connection));
            }
        }
    }

    fn finish_open_later(
        &mut self,
        (env, id): (String, String),
        generation: u64,
        pending: Pending,
        cx: &mut Context<'_, Self>,
    ) {
        let started = Instant::now();
        self.threads.generation = self.threads.generation.wrapping_add(1);
        let read = self.threads.generation;
        let key = (env.clone(), id.clone());
        self.threads.reads.insert(key.clone(), read);
        cx.spawn(async move |this, cx| {
            let window = pending.await.ok().flatten();
            let _ = this.update(cx, |app, cx| {
                let Some(slot) = app
                    .threads
                    .engines
                    .get_mut(&env)
                    .filter(|slot| slot.generation == generation)
                else {
                    return;
                };
                if app.threads.reads.get(&key) != Some(&read) || !slot.engine.is_loading(&id) {
                    return;
                }
                app.threads.reads.remove(&key);
                slot.engine.finish_open(&id, window);
                if let Some(state) = slot.engine.thread_mut(&id)
                    && state.sequence.is_none()
                    && let Some((_, projection, sequence)) = app
                        .threads
                        .launched
                        .take_if(|(launched, _, _)| *launched == id)
                {
                    state.apply_projection(projection, sequence);
                }
                if app
                    .threads
                    .launched_state
                    .as_ref()
                    .is_some_and(|s| s.thread_id == id)
                {
                    app.threads.launched_state = None;
                }
                let has_live_subagents = slot.engine.has_live_subagents(&id);
                if let Some((_, opened_at)) = app.perf_open.as_ref().filter(|(open, _)| *open == id)
                {
                    conn_client::perf_log!(
                        "app.applied thread={id} kind=device entries={} apply_ms={:.1} +{:.1}ms",
                        app.thread(&id).map_or(0, |t| t.entries.len()),
                        conn_client::perf::ms_since(started),
                        conn_client::perf::ms_since(*opened_at),
                    );
                }
                app.note_child_open(&id, false, "device");
                if has_live_subagents {
                    app.schedule_work_demand(cx);
                }
                if app.task_agent_thread() == Some(id.as_str()) {
                    app.sync_task_agent_chat(cx);
                }
                app.sync_chat(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Keeps a launched thread's first projection until its window opens.
    pub(super) fn remember_launch(
        &mut self,
        id: String,
        projection: conn_contract::OrchestrationV2ThreadProjection,
        sequence: Option<i64>,
    ) {
        let env = self.thread_env(&id).map(str::to_owned);
        if env.is_some_and(|env| self.threads.engines.contains_key(&env)) {
            let mut state = ThreadState::new(id.clone());
            state.apply_projection(projection.clone(), sequence);
            self.threads.launched_state = Some(state);
            self.threads.launched = Some((id, projection, sequence));
        } else {
            let mut state = ThreadState::new(id.clone());
            state.apply_projection(projection, sequence);
            self.threads.local.insert(id, state);
        }
    }

    /// Notes that a linked environment's live shell synchronized, or stopped being live.
    pub(super) fn linked_shell_synced(&mut self, env: &str, synced: bool) {
        if synced {
            self.threads.synced.insert(env.to_owned());
        } else {
            self.threads.synced.remove(env);
        }
    }

    /// Brings every engine's kept set in line with its environment's shell, a moment after the
    /// last shell change.
    pub(super) fn schedule_kept(&mut self, cx: &mut Context<'_, Self>) {
        if self.threads.kept_scheduled || self.threads.engines.is_empty() {
            return;
        }
        self.threads.kept_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(KEPT_DELAY).await;
            let _ = this.update(cx, |app, cx| {
                app.threads.kept_scheduled = false;
                app.update_kept();
                app.schedule_kept_due(cx);
            });
        })
        .detach();
    }

    /// Brings the kept sets in line again when a thread that stopped working has had time for
    /// its last events, so its stream ends without waiting for another shell change.
    fn schedule_kept_due(&mut self, cx: &mut Context<'_, Self>) {
        let Some(due) = self
            .threads
            .engines
            .values()
            .filter_map(|slot| slot.engine.kept_due())
            .min()
        else {
            return;
        };
        if self.threads.kept_due.is_some_and(|at| at <= due) {
            return;
        }
        self.threads.kept_due = Some(due);
        cx.spawn(async move |this, cx| {
            let wait = due.saturating_duration_since(Instant::now());
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |app, cx| {
                if app.threads.kept_due == Some(due) {
                    app.threads.kept_due = None;
                }
                app.schedule_kept(cx);
            });
        })
        .detach();
    }

    fn update_kept(&mut self) {
        let primary = self.server_url.clone();
        let origins = self.linked.origins();
        for (env, slot) in &mut self.threads.engines {
            if Some(env) == primary.as_ref() {
                if !self.shell.synchronized {
                    continue;
                }
                slot.engine
                    .update_kept_where(&self.shell, |id| !origins.is_linked_thread(id));
            } else if self.threads.synced.contains(env)
                && let Some(shell) = self.linked.shell_for_cache(env)
            {
                slot.engine.update_kept(shell);
            }
        }
    }

    /// How many threads each environment's engine streams, for the automation hook.
    #[cfg(feature = "automation")]
    pub(super) fn coverage(&self) -> Vec<(String, conn_cache::Coverage)> {
        self.threads
            .engines
            .iter()
            .map(|(env, slot)| (env.clone(), slot.engine.coverage()))
            .collect()
    }

    /// Until the user visits the minimap, its ticks come from the current page.
    pub(super) fn cached_outline(&self, id: &str) -> Option<Arc<ThreadOutline>> {
        let key = (self.thread_env(id)?.to_owned(), id.to_owned());
        self.threads
            .outlines
            .get(&key)
            .map(|(_, outline)| Arc::clone(outline))
    }

    fn refresh_selected_outline(&mut self, cx: &mut Context<'_, Self>) {
        let Some(id) = self.layout.selected_thread_id.clone() else {
            return;
        };
        let Some(env) = self.thread_env(&id) else {
            return;
        };
        let key = (env.to_owned(), id.clone());
        let Some(stamp) = self.shell.find_thread(&id).map(|t| t.updated_at.clone()) else {
            return;
        };
        if self
            .threads
            .outlines
            .get(&key)
            .is_some_and(|(read, _)| *read == stamp)
            || self.threads.outline_loading.contains(&key)
            || !self.thread_connected(&id)
        {
            return;
        }
        let Some(connection) = self.connection_for_thread(&id) else {
            return;
        };
        self.threads.outline_loading.insert(key.clone());
        let generation = self.connection_gen;
        cx.spawn(async move |this, cx| {
            let result = connection.fetch_thread_outline(&id).await;
            let _ = this.update(cx, |app, cx| {
                if app.connection_gen != generation {
                    return;
                }
                app.threads.outline_loading.remove(&key);
                if app.thread_env(&id) != Some(key.0.as_str()) || app.thread(&id).is_none() {
                    return;
                }
                match result {
                    Ok(outline) => {
                        let markers = outline
                            .markers
                            .into_iter()
                            .enumerate()
                            .map(|(index, m)| TocEntry {
                                turn_number: index + 1,
                                item_index: 0,
                                entry_id: m.entry_id,
                                preview: m.preview,
                                assistant_preview: m.assistant_preview,
                                is_agent_prompt: m.is_agent_prompt,
                                has_checkpoint: m.has_checkpoint,
                                has_error: m.has_error,
                            })
                            .collect();
                        // Only threads still in memory keep theirs.
                        let held: HashSet<_> = app
                            .threads
                            .outlines
                            .keys()
                            .filter(|(_, kept)| app.thread(kept).is_some())
                            .cloned()
                            .collect();
                        app.threads.outlines.retain(|kept, _| held.contains(kept));
                        app.threads
                            .outlines
                            .insert(key, (stamp, Arc::new(ThreadOutline::new(markers))));
                        if app.layout.selected_thread_id.as_ref() == Some(&id) {
                            app.sync_chat(cx);
                        }
                    }
                    Err(err) => {
                        eprintln!("thread outline: {err}");
                    }
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) use crate::ui_tests::details_tasks::{THREAD, snapshot};
    use crate::ui_tests::{kitchen_sink_shell, mount_app};
    use conn_client::{ClientEvent, Credential, ServerConfig};
    use gpui_kit::{Entity, TestAppContext};
    use serde_json::{Value, json};

    pub(super) const ENV: &str = "http://127.0.0.1:9/";
    pub(super) const OTHER: &str = "thread-failed";

    /// An app whose primary environment keeps its threads in `db`, on a server that never answers.
    fn app_on(cx: &mut TestAppContext, db: &std::path::Path) -> Entity<ConnMacApp> {
        let app = launch_on(cx, db);
        cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
        app
    }

    /// [`app_on`] before the server sent any shell item.
    pub(super) fn launch_on(cx: &mut TestAppContext, db: &std::path::Path) -> Entity<ConnMacApp> {
        let (_, app) = mount_app(cx);
        let config = ServerConfig {
            http_base_url: url::Url::parse(ENV).expect("server URL"),
            credential: Credential::Bearer("test".into()),
        };
        let (connection, _events) = Connection::start(config, crate::live::RT.handle());
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.threads = Threads {
                    db: Some(db.to_owned()),
                    ..Threads::default()
                };
                app.server_url = Some(ENV.to_owned());
                // A launch with a server starts with an empty list, not the demo.
                app.shell = conn_state::ShellState::default();
                app.reapply_hub_filings();
                app.start_engine_now_for_test(ENV, connection, cx);
            })
        });
        app
    }

    pub(super) fn entry_ids(app: &ConnMacApp, id: &str) -> Vec<String> {
        app.thread(id)
            .map(|t| t.entries.iter().map(|e| e.id().to_owned()).collect())
            .unwrap_or_default()
    }

    /// A thread opens through its engine, stays in memory when the user switches away, and a
    /// fresh app on the same device draws it before any stream item arrives.
    #[gpui_kit::test]
    async fn an_opened_thread_reopens_from_the_device(cx: &mut TestAppContext) {
        // The engine answers from its database task on the runtime thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().expect("database folder");
        let db = dir.path().join("threads.sqlite3");
        let first = app_on(cx, &db);
        cx.update(|cx| {
            first.update(cx, |app, cx| {
                app.select_thread(THREAD, cx);
                let item = conn_contract::from_json(snapshot(None, false)).expect("snapshot");
                app.apply_event_for_test(
                    ClientEvent::Thread {
                        thread_id: THREAD.to_owned(),
                        item,
                        generation: None,
                    },
                    cx,
                );
            })
        });
        cx.condition(&first, |app, _| !entry_ids(app, THREAD).is_empty())
            .await;
        let drawn = cx.read(|cx| entry_ids(first.read(cx), THREAD));

        // The other thread's window is read after the first one's rows were written.
        cx.update(|cx| first.update(cx, |app, cx| app.select_thread(OTHER, cx)));
        cx.condition(&first, |app, _| app.thread(OTHER).is_some())
            .await;
        cx.read(|cx| assert_eq!(entry_ids(first.read(cx), THREAD), drawn, "kept in memory"));

        let second = app_on(cx, &db);
        cx.update(|cx| second.update(cx, |app, cx| app.select_thread(THREAD, cx)));
        cx.condition(&second, |app, _| !entry_ids(app, THREAD).is_empty())
            .await;
        cx.read(|cx| {
            let app = second.read(cx);
            assert_eq!(entry_ids(app, THREAD), drawn, "drawn from the device");
            assert!(
                app.selected_timeline().is_some_and(|t| !t.synchronized),
                "ready to draw, not caught up"
            );
            assert!(
                app.chat.read(cx).timeline_rows_for_test() > 0,
                "rows, no loader"
            );
        });
    }

    /// The thread list saved on one launch draws on the next before the server sends any
    /// shell item, and is not taken as current.
    #[gpui_kit::test]
    async fn the_saved_thread_list_draws_before_the_server_answers(cx: &mut TestAppContext) {
        // The engine answers from its database task on the runtime thread.
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().expect("database folder");
        let db = dir.path().join("threads.sqlite3");
        let first = app_on(cx, &db);
        cx.update(|cx| {
            first.update(cx, |app, cx| {
                app.shell.synchronized = true;
                app.save_primary_shell(true);
                // The database task answers this read after the save.
                app.select_thread(OTHER, cx);
            })
        });
        cx.condition(&first, |app, _| app.thread(OTHER).is_some())
            .await;
        let ids = |shell: &conn_state::ShellState| -> Vec<String> {
            shell.threads.iter().map(|t| t.id.clone()).collect()
        };
        let saved = cx.read(|cx| ids(&first.read(cx).shell));
        assert!(!saved.is_empty());

        let second = launch_on(cx, &db);
        cx.read(|cx| {
            let app = second.read(cx);
            assert_eq!(ids(&app.shell), saved, "drawn from the device");
            assert!(!app.shell.synchronized, "not current yet");
        });
    }

    /// The shell is subscribed while the engine opens. A server snapshot that comes first stays:
    /// the saved list does not draw over it. The thread it opens waits for the engine and opens
    /// from it, never on a plain stream that would only be replaced.
    #[gpui_kit::test]
    async fn a_shell_that_comes_while_the_engine_opens_stays_and_its_thread_waits_for_the_engine(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().expect("database folder");
        let db = dir.path().join("threads.sqlite3");
        // A launch before saved a longer list on the device.
        let first = app_on(cx, &db);
        cx.update(|cx| {
            first.update(cx, |app, _| {
                app.shell.synchronized = true;
                app.save_primary_shell(true);
            })
        });
        cx.read(|cx| first.read(cx).flush_primary_engine_for_test());
        let saved = cx.read(|cx| first.read(cx).shell.threads.len());
        assert!(saved > 1);
        let thread = cx.read(|cx| {
            serde_json::to_value(
                first
                    .read(cx)
                    .shell
                    .find_thread("thread-selected")
                    .expect("saved thread"),
            )
            .expect("thread encodes")
        });

        let (_, app) = mount_app(cx);
        let config = ServerConfig {
            http_base_url: url::Url::parse(ENV).expect("server URL"),
            credential: Credential::Bearer("test".into()),
        };
        let (connection, _events) = Connection::start(config, crate::live::RT.handle());
        let (path, generation) = cx.update(|cx| {
            app.update(cx, |app, _| {
                app.threads = Threads {
                    db: Some(db.clone()),
                    ..Threads::default()
                };
                app.server_url = Some(ENV.to_owned());
                app.shell = conn_state::ShellState::default();
                app.layout.selected_thread_id = None;
                app.begin_engine(ENV).expect("an engine opens")
            })
        });
        let shell_item = |cx: &mut TestAppContext, item: Value| {
            let item = conn_contract::from_json(item).expect("shell item");
            cx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.apply_event_for_test(ClientEvent::Shell(item), cx)
                })
            });
        };
        shell_item(
            cx,
            json!({"kind": "snapshot", "snapshot": {"schemaVersion": 1, "snapshotSequence": 200,
                "projects": [], "threads": [thread], "archivedThreads": []}}),
        );
        shell_item(cx, json!({"kind": "synchronized"}));
        let key = (ENV.to_owned(), "thread-selected".to_owned());
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(
                app.layout.selected_thread_id.as_deref(),
                Some("thread-selected")
            );
            assert!(!app.threads.open.contains_key(&key), "waits for the engine");
        });

        let opened = crate::live::RT.block_on(open_engine(path, ENV.to_owned(), connection));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.engine_opened(ENV, generation, opened, Duration::ZERO, cx);
            })
        });
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.shell.sequence, Some(200), "the server's shell stays");
            assert_eq!(
                app.shell.threads.len(),
                1,
                "the saved list did not draw over it"
            );
            assert!(matches!(
                app.threads.open.get(&key),
                Some(Opened::Engine(g)) if *g == generation
            ));
        });
    }

    /// A linked shell that merged while the engine opened never wins a row the saved primary
    /// list also holds: the primary copy draws, as it would once the server's shell arrives.
    #[gpui_kit::test]
    async fn the_saved_list_keeps_its_rows_over_a_linked_shell_that_merged_while_it_opened(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().expect("database folder");
        let db = dir.path().join("threads.sqlite3");
        let first = app_on(cx, &db);
        cx.update(|cx| {
            first.update(cx, |app, _| {
                app.shell.synchronized = true;
                app.save_primary_shell(true);
            })
        });
        cx.read(|cx| first.read(cx).flush_primary_engine_for_test());

        let (_, app) = mount_app(cx);
        let config = ServerConfig {
            http_base_url: url::Url::parse(ENV).expect("server URL"),
            credential: Credential::Bearer("test".into()),
        };
        let (connection, _events) = Connection::start(config, crate::live::RT.handle());
        let (path, generation) = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.threads = Threads {
                    db: Some(db.clone()),
                    ..Threads::default()
                };
                app.server_url = Some(ENV.to_owned());
                app.shell = conn_state::ShellState::default();
                let opening = app.begin_engine(ENV).expect("an engine opens");
                // A machine listing the same thread ids merges into the empty list meanwhile.
                app.add_linked_shell_for_test("mini", "mini", kitchen_sink_shell(), cx);
                opening
            })
        });
        cx.read(|cx| {
            assert_eq!(
                app.read(cx).linked_environment_of_thread("thread-selected"),
                Some("mini"),
                "the linked copy lists while nothing else does"
            );
        });

        let opened = crate::live::RT.block_on(open_engine(path, ENV.to_owned(), connection));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.engine_opened(ENV, generation, opened, Duration::ZERO, cx);
            })
        });
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.shell.sequence, Some(100), "the saved list drew");
            assert_eq!(
                app.linked_environment_of_thread("thread-selected"),
                None,
                "the primary copy wins the collision"
            );
            assert!(app.shell.find_thread("thread-selected").is_some());
        });
    }

    /// A `not found` thread stream refusal forgets the dead thread from the engine even when
    /// it is not currently open, without queueing it for retry.
    #[gpui_kit::test]
    async fn a_not_found_stream_refusal_forgets_a_dead_thread(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().expect("database folder");
        let db = dir.path().join("threads.sqlite3");
        let app = app_on(cx, &db);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let item = conn_contract::from_json(snapshot(None, false)).expect("snapshot");
                app.apply_event_for_test(
                    ClientEvent::Thread {
                        thread_id: THREAD.to_owned(),
                        item,
                        generation: None,
                    },
                    cx,
                );
                assert!(
                    app.threads
                        .engines
                        .get(ENV)
                        .is_some_and(|slot| slot.engine.stored(THREAD)),
                    "stored before refusal"
                );
                app.apply_event_for_test(
                    ClientEvent::StreamEnded {
                        tag: "orchestration.subscribeThread".to_owned(),
                        key: THREAD.to_owned(),
                        error: Some(
                            r#"[{"_tag":"Fail","error":{"_tag":"OrchestrationV2GetThreadProjectionError","message":"Thread does not exist."}}]"#
                                .to_owned(),
                        ),
                        generation: None,
                    },
                    cx,
                );
                assert!(
                    app.threads
                        .engines
                        .get(ENV)
                        .is_some_and(|slot| !slot.engine.stored(THREAD)),
                    "dead thread forgotten"
                );
                assert!(!app.ended_threads.contains(THREAD));
            })
        });
    }
}
