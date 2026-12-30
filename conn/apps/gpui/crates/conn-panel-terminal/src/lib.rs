//! Terminal surface powered by `alacritty_terminal` 0.26 and a custom GPUI Element.
//!
//! The terminal belongs to the thread on screen. A thread on this Mac's own server gets the
//! user's login shell in a local PTY, started lazily on first display in the thread's folder
//! (fallback `$HOME` for an unbound thread). A thread bound to its own folder starts only in that
//! folder, after [`folder::verify_bound_folder`] checks it off the UI thread before each launch;
//! it never falls back to another directory. A thread on a linked environment gets a shell on
//! that machine instead, and its folder is never checked against this Mac's filesystem:
//! the panel attaches to the thread's `terminal.*` RPCs on that environment's connection and
//! feeds the output into the same emulator. Sessions are kept per environment and thread.
//! Repaints happen only on output (no continuous animation/blink loop), and a local PTY child is
//! killed when its session is dropped.

use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, EventListener, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::index::{Column, Line as GridLine, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{
    CursorShape, CursorStyle as AnsiCursorStyle, Processor as AnsiProcessor,
};
use conn_client::{ClientError, Connection};
use conn_contract::TerminalAttachStreamEvent;
use conn_state::terminal_settings::{CursorStyle as TerminalCursorStyle, TerminalSettings};
use conn_theme::Tokens;
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, BorderStyle, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, DispatchPhase,
    Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable,
    Font, FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId,
    InteractiveElement, IntoElement, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Role, ScrollDelta,
    ScrollEvent, ShapedLine, StrikethroughStyle, Style, Styled, Task, TestSupportExt as _,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, div, fill, font, outline, point,
    px, relative, size,
};
use polling::{Event as PollEvent, PollMode, Poller};
use tokio::sync::{mpsc, watch};

use self::palette::{KeyInput, TerminalKeyAction, TerminalPalette, dim_rgb8, encode_terminal_key};
use self::target::{DEFAULT_TERMINAL_ID, attach_input, write_chunks};
pub use self::target::{SessionKey, TerminalFolder, TerminalStart, TerminalTarget};
use conn_ui::color::{Rgb8, rgb8_to_hsla, to_hsla};

pub mod demo;
pub mod folder;
mod palette;
pub mod settings;
pub mod target;

const TERMINAL_PAD_START_PX: f32 = 16.0;
/// Smallest top padding above the first terminal row (very tall cells).
const TERMINAL_PAD_TOP_MIN_PX: f32 = 4.0;
const TERMINAL_PAD_END_PX: f32 = 12.0;
const TERMINAL_PAD_BOTTOM_PX: f32 = 12.0;
/// The centre line of the floating actions, from the panel's top edge.
const ACTIONS_CENTRE_PX: f32 = chrome::BAR_INSET_PX + chrome::BAR_CONTROL_PX / 2.0;

/// Top padding that centres the first terminal row on the floating actions' centre line.
fn terminal_pad_top(cell_height: f32) -> f32 {
    (ACTIONS_CENTRE_PX - cell_height / 2.0).max(TERMINAL_PAD_TOP_MIN_PX)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GridSize {
    cols: u16,
    rows: u16,
    cell_width: f32,
    cell_height: f32,
}

impl Default for GridSize {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            cell_width: 8.0,
            cell_height: 18.0,
        }
    }
}

impl GridSize {
    /// The whole cells that fit in `area`.
    fn fitting(area: gpui_kit::Size<Pixels>, cell_width: f32, cell_height: f32) -> Self {
        Self {
            cols: ((f32::from(area.width) / cell_width).floor() as u16).max(2),
            rows: ((f32::from(area.height) / cell_height).floor() as u16).max(1),
            cell_width,
            cell_height,
        }
    }

    fn window_size(self) -> WindowSize {
        WindowSize {
            num_lines: self.rows,
            num_cols: self.cols,
            cell_width: self.cell_width.round().max(1.0) as u16,
            cell_height: self.cell_height.round().max(1.0) as u16,
        }
    }
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.cols)
    }
}

enum TermNote {
    Wakeup,
    Exited,
    Copy(String),
    /// A remote terminal broke: the server refused it. The shell is gone for good.
    Failed(String),
    /// The terminal another Mac opened does not run on the server, so there is none to join.
    NotRunning,
    /// The server showed its terminal for the first time: it runs.
    Joined,
    /// The connection to a remote terminal dropped. The reader attaches again by itself.
    Reconnecting,
    /// A remote terminal attached again and repainted its screen.
    Reconnected,
    /// A `terminal.write` did not reach the server, so some typed input may be missing.
    InputLost,
}

struct SharedState {
    dirty: AtomicBool,
    sender: OnceLock<EventLoopSender>,
    notes: mpsc::UnboundedSender<TermNote>,
    /// The shell's answer to Clear, looked for in the output before the emulator gets it.
    answer: Mutex<ClearAnswer>,
    /// The Clears the terminal's server still has to carry out.
    owed: Mutex<OwedClears>,
}

impl SharedState {
    fn new(notes: mpsc::UnboundedSender<TermNote>) -> Self {
        Self {
            dirty: AtomicBool::new(false),
            sender: OnceLock::new(),
            notes,
            answer: Mutex::default(),
            owed: Mutex::default(),
        }
    }

    fn answer(&self) -> MutexGuard<'_, ClearAnswer> {
        self.answer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owed(&self) -> MutexGuard<'_, OwedClears> {
        self.owed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone)]
struct Listener(Arc<SharedState>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::Wakeup => {
                // Coalesce bursts of PTY output into a single UI repaint notification.
                if !self.0.dirty.swap(true, Ordering::AcqRel) {
                    let _ = self.0.notes.send(TermNote::Wakeup);
                }
            }
            TermEvent::Exit | TermEvent::ChildExit(_) => {
                let _ = self.0.notes.send(TermNote::Exited);
            }
            TermEvent::ClipboardStore(_, text) => {
                let _ = self.0.notes.send(TermNote::Copy(text));
            }
            _ => {}
        }
    }
}

/// Whether a session's shell is a live local child: not ended, and not on a server.
fn local_pty_alive(exited: bool, remote: bool) -> bool {
    !exited && !remote
}

/// Live terminal session owned by [`TerminalPanel`]: a local PTY, or a shell on a linked
/// environment ([`RemoteLink`]). Kills a local child process on drop; a remote shell keeps
/// running on its server and the next attach picks it up again.
struct TerminalSession {
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<SharedState>,
    #[cfg(unix)]
    child_pid: Option<i32>,
    size: GridSize,
    exited: bool,
    failed: Option<String>,
    /// Set when the shell runs on the thread's server.
    remote: Option<RemoteLink>,
    /// A remote terminal lost its connection and attaches again. Typing waits until it has.
    reconnecting: bool,
    /// A write may not have reached a remote shell; shown until the next keystroke.
    input_lost: bool,
    /// A local shell waits for its bound folder's check before it starts.
    checking_folder: bool,
    /// There is no terminal to join, so Restart has none to end.
    not_joined: bool,
    /// The server has shown this session its terminal.
    joined: bool,
    /// The folder check of a local launch; dropping the session cancels it.
    _launch_task: Option<Task<()>>,
    /// Where a local shell started.
    launched_in: Option<PathBuf>,
    _events_task: Task<()>,
}

/// A request for the server that owns a remote terminal, sent in order.
enum RemoteOp {
    Write(String),
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Empties the server's history, then has the shell draw its prompt into it.
    Clear,
    /// Only the second half of that.
    Redraw,
}

/// What the reader and the writer of one remote terminal share with the panel.
struct RemoteState {
    /// The grid size (`cols << 16 | rows`), so an attach after a reconnect uses the size now.
    size: AtomicU32,
    /// The server has this session attached: requests may go out. False while it reattaches.
    online: watch::Sender<bool>,
    /// A `terminal.clear` is on its way.
    clearing: watch::Sender<bool>,
}

impl RemoteState {
    fn new(size: GridSize) -> Self {
        let (online, _) = watch::channel(false);
        let (clearing, _) = watch::channel(false);
        let state = Self {
            size: AtomicU32::new(0),
            online,
            clearing,
        };
        state.set_size(size);
        state
    }

    fn set_size(&self, size: GridSize) {
        self.size.store(
            (u32::from(size.cols) << 16) | u32::from(size.rows),
            Ordering::Release,
        );
    }

    fn cols_rows(&self) -> (u16, u16) {
        let packed = self.size.load(Ordering::Acquire);
        (
            u16::try_from(packed >> 16).unwrap_or(u16::MAX),
            u16::try_from(packed & 0xFFFF).unwrap_or(u16::MAX),
        )
    }
}

/// The connection to a terminal on the thread's own server (`terminal.attach` stream plus
/// `terminal.write`, `.resize` and `.clear` calls). Dropping it ends the stream.
struct RemoteLink {
    connection: Connection,
    ops: mpsc::UnboundedSender<RemoteOp>,
    state: Arc<RemoteState>,
    _reader: Task<()>,
    _writer: Task<()>,
}

impl RemoteLink {
    fn clear(&self, shared: &SharedState, kept: KeptRow) {
        shared.owed().ask(kept);
        let _ = self.ops.send(RemoteOp::Clear);
    }
}

impl TerminalSession {
    /// A session with an empty screen and no shell yet.
    fn empty(
        config: Config,
        size: GridSize,
        key: SessionKey,
        cx: &mut Context<'_, TerminalPanel>,
    ) -> Self {
        let (notes_tx, mut notes_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(SharedState::new(notes_tx));
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &size,
            Listener(shared.clone()),
        )));
        let events_task = cx.spawn(async move |this, cx| {
            while let Some(note) = notes_rx.recv().await {
                let alive = this.update(cx, |panel, cx| panel.handle_note(&key, note, cx));
                if alive.is_err() {
                    break;
                }
            }
        });
        Self {
            term,
            shared,
            #[cfg(unix)]
            child_pid: None,
            size,
            exited: false,
            failed: None,
            remote: None,
            reconnecting: false,
            input_lost: false,
            checking_folder: false,
            not_joined: false,
            joined: false,
            _launch_task: None,
            launched_in: None,
            _events_task: events_task,
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if let Some(sender) = self.shared.sender.get() {
            let _ = sender.send(Msg::Shutdown);
        }
        #[cfg(unix)]
        if let Some(pid) = self.child_pid.take()
            && pid > 0
            && !self.exited
        {
            // SAFETY: `pid` is the child shell's own process ID returned by `tty::new` (which
            // starts the shell in a new session via setsid, making `-pid` its process group).
            // Sending SIGHUP asks the login shell and its foreground jobs to exit cleanly.
            unsafe {
                libc::kill(-pid, libc::SIGHUP);
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
}

/// Last painted terminal viewport origin and cell geometry, for pointer-to-cell hit testing.
#[derive(Clone, Copy, Debug, PartialEq)]
struct DrawnAt {
    origin: Point<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
}

/// Interactive terminal panel backed by `alacritty_terminal`. It shows the session of the thread
/// on screen ([`TerminalTarget`]); sessions of other threads stay alive beside it.
pub struct TerminalPanel {
    tokens: Tokens,
    palette: TerminalPalette,
    /// The thread on screen: its session key, folder, machine name and where its shell runs.
    target: TerminalTarget,
    /// The connection of the thread's environment, for a remote shell.
    connection: Option<Connection>,
    sessions: HashMap<SessionKey, TerminalSession>,
    /// Terminals whose session went before their server had carried out a Clear. The next session
    /// asks for what is left of it.
    owed_clears: HashMap<SessionKey, Owed>,
    /// The last request for each terminal that has had its shell ([`TerminalStart::Asked`]).
    served: HashMap<SessionKey, u64>,
    /// When each session was last on screen (a tick of [`Self::shown_tick`]), so the cap on
    /// parked sessions lets the least recently shown go first.
    shown_at: HashMap<SessionKey, u64>,
    shown_tick: u64,
    focus: FocusHandle,
    marked: String,
    scroll_remainder: f32,
    drawn_at: Option<DrawnAt>,
    selecting: bool,
    /// The cursor style last given to the running terminal, to re-apply it when Settings changes.
    applied_cursor: Option<(TerminalCursorStyle, bool)>,
    /// The blinking cursor is in its visible half, and the timer that flips it.
    blink_on: bool,
    blink_task: Option<Task<()>>,
}

/// How many sessions of threads not on screen may stay before the least recently shown remote
/// or exited ones go. A live local shell is never dropped this way: dropping it ends its jobs.
pub const MAX_PARKED_SESSIONS: usize = 8;

/// Half a blink period: the cursor is visible for this long, then hidden for this long. The
/// Settings example blinks on the same period (`terminal_demo`).
pub const CURSOR_BLINK_MS: u64 = 530;

impl fmt::Debug for TerminalPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TerminalPanel")
            .field("target", &self.target)
            .field("sessions", &self.sessions.len())
            .finish_non_exhaustive()
    }
}

impl TerminalPanel {
    pub fn new(tokens: Tokens, cx: &mut Context<'_, Self>) -> Self {
        let palette = TerminalPalette::from_tokens(&tokens);
        Self {
            tokens,
            palette,
            target: TerminalTarget::default(),
            connection: None,
            sessions: HashMap::new(),
            owed_clears: HashMap::new(),
            served: HashMap::new(),
            shown_at: HashMap::new(),
            shown_tick: 0,
            focus: cx.focus_handle(),
            marked: String::new(),
            scroll_remainder: 0.0,
            drawn_at: None,
            selecting: false,
            applied_cursor: None,
            blink_on: true,
            blink_task: None,
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.palette = TerminalPalette::from_tokens(&tokens);
        self.tokens = tokens;
        cx.notify();
    }

    /// The session of the thread on screen.
    fn session(&self) -> Option<&TerminalSession> {
        self.sessions.get(&self.target.key)
    }

    fn session_mut(&mut self) -> Option<&mut TerminalSession> {
        self.sessions.get_mut(&self.target.key)
    }

    /// Points the terminal at the thread on screen: its machine, folder and connection. The
    /// thread's own session shows (a new one starts on the next [`Self::ensure_started`]); the
    /// sessions of other threads are kept but never shown here.
    pub fn set_target(
        &mut self,
        target: TerminalTarget,
        connection: Option<Connection>,
        cx: &mut Context<'_, Self>,
    ) {
        // A session that ran over a connection the thread no longer has (the link was renewed)
        // starts again over the new one; its shell kept running on the server.
        let stale: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(key, session)| {
                session.remote.as_ref().is_some_and(|link| {
                    **key == target.key
                        && connection
                            .as_ref()
                            .is_some_and(|new| !new.same_connection(&link.connection))
                })
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.remove_session(&key);
        }
        if self.target == target && same_connection(self.connection.as_ref(), connection.as_ref()) {
            return;
        }
        let moved = self.target.key != target.key;
        self.mark_shown();
        self.target = target;
        self.connection = connection;
        self.mark_shown();
        if moved {
            self.trim_parked();
        }
        cx.notify();
    }

    /// Records that the session on screen is shown now.
    fn mark_shown(&mut self) {
        self.shown_tick += 1;
        if self.sessions.contains_key(&self.target.key) {
            self.shown_at
                .insert(self.target.key.clone(), self.shown_tick);
        }
    }

    /// Whether a parked session may be dropped: its shell lives on the server (it attaches
    /// again, with its scrollback, when shown) or has ended. A live local shell may not.
    fn droppable(session: &TerminalSession) -> bool {
        session.remote.is_some() || session.exited
    }

    /// Drops the least recently shown droppable sessions while more than
    /// [`MAX_PARKED_SESSIONS`] sessions are parked. Returns how many went.
    fn trim_parked(&mut self) -> usize {
        let parked = self
            .sessions
            .keys()
            .filter(|key| **key != self.target.key)
            .count();
        let Some(excess) = parked.checked_sub(MAX_PARKED_SESSIONS).filter(|n| *n > 0) else {
            return 0;
        };
        let mut candidates: Vec<(u64, SessionKey)> = self
            .sessions
            .iter()
            .filter(|(key, session)| **key != self.target.key && Self::droppable(session))
            .map(|(key, _)| (self.shown_at.get(key).copied().unwrap_or(0), key.clone()))
            .collect();
        candidates.sort_by_key(|(tick, _)| *tick);
        let mut dropped = 0;
        for (_, key) in candidates.into_iter().take(excess) {
            self.remove_session(&key);
            dropped += 1;
        }
        dropped
    }

    fn remove_session(&mut self, key: &SessionKey) -> Option<TerminalSession> {
        self.shown_at.remove(key);
        let session = self.sessions.remove(key)?;
        if let Some(owed) = session.shared.owed().rest() {
            self.owed_clears.insert(key.clone(), owed);
        }
        Some(session)
    }

    /// A deleted thread's terminal goes with it: its emulator and scrollback, and its shell (a
    /// local shell is hung up, as closing its window would). `environment` is the thread's linked
    /// environment, `None` for the primary one. Returns how many sessions went.
    pub fn forget_thread(
        &mut self,
        environment: Option<&str>,
        thread: &str,
        cx: &mut Context<'_, Self>,
    ) -> usize {
        let keys: Vec<SessionKey> = self
            .sessions
            .keys()
            .filter(|key| {
                key.thread.as_deref() == Some(thread) && key.environment.as_deref() == environment
            })
            .cloned()
            .collect();
        for key in &keys {
            self.remove_session(key);
            self.owed_clears.remove(key);
        }
        if !keys.is_empty() {
            cx.notify();
        }
        keys.len()
    }

    /// Drops the parked sessions of threads that are gone from the lists (archived, settled
    /// away or deleted elsewhere), when they are droppable. A live local shell stays: the thread
    /// can come back and its jobs may still run. Returns how many went.
    pub fn release_gone(&mut self, gone: impl Fn(&SessionKey) -> bool) -> usize {
        let keys: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(key, session)| {
                **key != self.target.key && Self::droppable(session) && gone(key)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in &keys {
            self.remove_session(key);
        }
        keys.len()
    }

    /// Whether a local shell this panel started still runs, on screen or parked: its jobs would
    /// end with the app. A shell on a server (a remote terminal) keeps running there, so it does
    /// not count. Conn's idle-gated auto-reload waits while this holds.
    #[must_use]
    pub fn has_live_local_pty(&self) -> bool {
        self.sessions
            .values()
            .any(|session| local_pty_alive(session.exited, session.remote.is_some()))
    }

    /// The keys of the sessions that are not on screen.
    pub fn parked_keys(&self) -> Vec<SessionKey> {
        self.sessions
            .keys()
            .filter(|key| **key != self.target.key)
            .cloned()
            .collect()
    }

    /// Test helper: adds a session for `key` that is not running a shell. `exited` makes it an
    /// ended one (droppable), else it stands for a live local shell.
    #[doc(hidden)]
    pub fn insert_session_for_test(
        &mut self,
        key: SessionKey,
        exited: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let config = terminal_config(&settings::current(cx));
        let mut session = TerminalSession::empty(config, GridSize::default(), key.clone(), cx);
        session.exited = exited;
        self.sessions.insert(key, session);
        self.mark_shown();
    }

    /// Test helper: what the panel shows now.
    #[doc(hidden)]
    pub fn target_for_test(&self) -> &TerminalTarget {
        &self.target
    }

    /// Test helper: every session, with where its shell runs (`local` or `remote`), by key.
    #[doc(hidden)]
    pub fn sessions_for_test(&self) -> Vec<(SessionKey, &'static str)> {
        let mut sessions: Vec<_> = self
            .sessions
            .iter()
            .map(|(key, session)| {
                let backend = if session.remote.is_some() {
                    "remote"
                } else {
                    "local"
                };
                (key.clone(), backend)
            })
            .collect();
        sessions.sort_by(|a, b| format!("{:?}", a.0).cmp(&format!("{:?}", b.0)));
        sessions
    }

    /// Test helper: the thread on screen waits for its server's connection.
    #[doc(hidden)]
    pub fn waiting_for_connection_for_test(&self) -> bool {
        self.waiting_for_connection()
    }

    /// Test helper: the shown terminal lost its connection and attaches again.
    #[doc(hidden)]
    pub fn reconnecting_for_test(&self) -> bool {
        self.session().is_some_and(|session| session.reconnecting)
    }

    /// Test helper: the shown terminal ended (the shell exited or failed).
    #[doc(hidden)]
    pub fn exited_for_test(&self) -> bool {
        self.session().is_some_and(|session| session.exited)
    }

    /// Test helper: why the shown terminal ended, when it failed.
    #[doc(hidden)]
    pub fn failure_for_test(&self) -> Option<String> {
        self.session().and_then(|session| session.failed.clone())
    }

    /// Test helper: where the shown local shell started, once it has.
    #[doc(hidden)]
    pub fn launched_in_for_test(&self) -> Option<PathBuf> {
        self.session()
            .and_then(|session| session.launched_in.clone())
    }

    /// Test helper: the shown local shell waits for its folder check.
    #[doc(hidden)]
    pub fn checking_folder_for_test(&self) -> bool {
        self.session()
            .is_some_and(|session| session.checking_folder)
    }

    /// Test helper: restarts the shown terminal, as its Restart button does.
    #[doc(hidden)]
    pub fn restart_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.restart_session(cx);
    }

    /// Test helper: the first screen row of the shown terminal, without trailing blanks.
    #[doc(hidden)]
    pub fn first_row_for_test(&self) -> String {
        self.session().map_or_else(String::new, |session| {
            let term = session.term.lock();
            (0..term.columns().min(80))
                .map(|col| term.grid()[GridLine(0)][Column(col)].c)
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
    }

    /// Test helper: every row of the shown terminal that has text, its history first.
    #[doc(hidden)]
    pub fn lines_for_test(&self) -> Vec<String> {
        self.session().map_or_else(Vec::new, |session| {
            let term = session.term.lock();
            let grid = term.grid();
            (grid.topmost_line().0..=grid.bottommost_line().0)
                .map(|line| row_text(grid, GridLine(line)).trim_end().to_owned())
                .filter(|text| !text.is_empty())
                .collect()
        })
    }

    /// Test helper: the row and column of the shown terminal's cursor.
    #[doc(hidden)]
    pub fn cursor_for_test(&self) -> Option<(i32, usize)> {
        let term = self.session()?.term.lock();
        let cursor = term.grid().cursor.point;
        Some((cursor.line.0, cursor.column.0))
    }

    /// Test helper: types `text` into the shown terminal, as the keyboard does.
    #[doc(hidden)]
    pub fn type_for_test(&mut self, text: &str, cx: &mut Context<'_, Self>) {
        self.send_text(text, cx);
    }

    /// Test helper: the grid as drawn last: its first cell, one cell's size, and how many columns
    /// and rows the emulator and the shell have.
    #[doc(hidden)]
    pub fn grid_for_test(&self) -> Option<(Bounds<Pixels>, u16, u16)> {
        let at = self.drawn_at?;
        let grid = self.session()?.size;
        let cell = Bounds::new(at.origin, size(at.cell_width, at.cell_height));
        Some((cell, grid.cols, grid.rows))
    }

    /// Test helper: the selected text, as Copy takes it.
    #[doc(hidden)]
    pub fn selection_for_test(&self) -> Option<String> {
        self.session()?.term.lock().selection_to_string()
    }

    /// The machine the shown terminal runs on, for the header (`Terminal · agent`).
    pub fn machine_label(&self) -> Option<&str> {
        self.target.label.as_deref()
    }

    /// Gives running terminals the cursor shape from Settings, once per change.
    fn apply_cursor_settings(&mut self, settings: &TerminalSettings) {
        let wanted = (settings.cursor_style, settings.cursor_blink);
        if self.applied_cursor == Some(wanted) {
            return;
        }
        self.applied_cursor = Some(wanted);
        for session in self.sessions.values() {
            session.term.lock().set_options(terminal_config(settings));
        }
    }

    /// Runs the blink timer while a blinking cursor is on a focused terminal, and only then:
    /// an idle or unfocused terminal repaints on output alone.
    fn sync_blink(&mut self, active: bool, cx: &mut Context<'_, Self>) {
        if !active {
            if self.blink_task.take().is_some() {
                self.blink_on = true;
            }
            return;
        }
        if self.blink_task.is_some() {
            return;
        }
        self.blink_on = true;
        self.blink_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(CURSOR_BLINK_MS))
                    .await;
                let alive = this.update(cx, |panel, cx| {
                    panel.blink_on = !panel.blink_on;
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// Whether the thread on screen waits for its server's connection before its shell can start.
    fn waiting_for_connection(&self) -> bool {
        self.target.remote && self.connection.is_none() && self.session().is_none()
    }

    /// Lazily starts the thread's shell on first display of the Terminal tab: a local PTY, or a
    /// shell on the thread's server. A remote thread whose server is not connected yet waits; it
    /// never falls back to this Mac.
    pub fn ensure_started(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(session) = self.session() {
            if !session.not_joined {
                if session.joined || session.exited {
                    self.serve_request();
                }
                return;
            }
            // There was none to join. Someone asked for it here since, or it stays that way.
            if self.open_request().is_none() || self.target.cwd.is_none() {
                return;
            }
        }
        let start = match self.target.start {
            TerminalStart::Asked(_) if self.open_request().is_some() => TerminalStart::Start,
            TerminalStart::Asked(_) => TerminalStart::Join,
            start => start,
        };
        self.start_as(start, false, cx);
    }

    /// The request the shown terminal has, while no shell was started or found for it.
    fn open_request(&self) -> Option<u64> {
        let TerminalStart::Asked(request) = self.target.start else {
            return None;
        };
        (self.served.get(&self.target.key) != Some(&request)).then_some(request)
    }

    /// The shown terminal's request has its shell: whatever becomes of that one, the request
    /// starts no other.
    fn serve_request(&mut self) {
        if let Some(request) = self.open_request() {
            self.served.insert(self.target.key.clone(), request);
        }
    }

    fn start_as(&mut self, start: TerminalStart, fresh: bool, cx: &mut Context<'_, Self>) {
        let key = self.target.key.clone();
        let owed = self.owed_clears.get(&key).cloned();
        let session = if start == TerminalStart::Never
            || (start == TerminalStart::Join && !self.target.remote)
        {
            let mut session = self.failed_session(&key, NOT_RUNNING.to_owned(), cx);
            session.not_joined = true;
            session
        } else if self.target.remote {
            let Some(connection) = self.connection.clone() else {
                return;
            };
            let join = start == TerminalStart::Join;
            self.start_remote_session(&key, connection, join, fresh, owed, cx)
        } else {
            match self.target.folder {
                TerminalFolder::Unbound => {
                    let cwd = resolve_cwd(self.target.cwd.as_deref());
                    self.start_session(&key, cwd, cx)
                }
                TerminalFolder::Bound => {
                    let path = self.target.cwd.clone().unwrap_or_default();
                    self.start_bound_session(&key, path, cx)
                }
                TerminalFolder::Invalid => {
                    self.failed_session(&key, folder::INVALID_BINDING.to_owned(), cx)
                }
            }
        };
        if session.remote.is_some() {
            self.owed_clears.remove(&key);
        }
        self.sessions.insert(key, session);
        self.mark_shown();
        cx.notify();
    }

    /// Moves keyboard focus to the terminal.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        window.focus(&self.focus, cx);
    }

    /// Restarts the shell of the thread on screen in its folder.
    fn restart_session(&mut self, cx: &mut Context<'_, Self>) {
        // Only a terminal that was here is ended first.
        let fresh = !self.session().is_some_and(|session| session.not_joined);
        self.remove_session(&self.target.key.clone());
        self.start_as(TerminalStart::Start, fresh, cx);
    }

    /// Clears the screen and the scrollback but for the row with the cursor, and has the shell
    /// draw its prompt again.
    fn clear_terminal(&mut self, cx: &mut Context<'_, Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let mut term = session.term.lock();
        let kept = KeptRow::of(&term);
        clear_screen(&mut term, &session.shared);
        drop(term);
        if let Some(link) = &session.remote {
            link.clear(&session.shared, kept);
        } else {
            self.write_bytes(FORM_FEED.as_bytes().to_vec());
        }
        cx.notify();
    }

    fn start_session(
        &self,
        key: &SessionKey,
        cwd: PathBuf,
        cx: &mut Context<'_, Self>,
    ) -> TerminalSession {
        let config = terminal_config(&settings::current(cx));
        let mut session = TerminalSession::empty(config, GridSize::default(), key.clone(), cx);
        launch_local(&mut session, cwd);
        session
    }

    /// A local session that ended before any shell started, saying why.
    fn failed_session(
        &self,
        key: &SessionKey,
        why: String,
        cx: &mut Context<'_, Self>,
    ) -> TerminalSession {
        let config = terminal_config(&settings::current(cx));
        let mut session = TerminalSession::empty(config, GridSize::default(), key.clone(), cx);
        session.exited = true;
        session.failed = Some(why);
        session
    }

    /// A local session for a thread bound to `path`. The folder is checked on the background
    /// executor; the shell starts in it only when the check passes and the session is still the
    /// one this launch made. A failed check ends the session with the reason and starts nothing
    /// anywhere else. Restart (or a new session after the panel remounts) checks again.
    fn start_bound_session(
        &self,
        key: &SessionKey,
        path: String,
        cx: &mut Context<'_, Self>,
    ) -> TerminalSession {
        let config = terminal_config(&settings::current(cx));
        let mut session = TerminalSession::empty(config, GridSize::default(), key.clone(), cx);
        session.checking_folder = true;
        let check = cx
            .background_executor()
            .spawn(async move { folder::verify_bound_folder(&path) });
        let key = key.clone();
        session._launch_task = Some(cx.spawn(async move |this, cx| {
            let checked = check.await;
            let _ = this.update(cx, |panel, cx| {
                let Some(session) = panel.sessions.get_mut(&key) else {
                    return;
                };
                if !session.checking_folder {
                    return;
                }
                session.checking_folder = false;
                match checked {
                    Ok(cwd) => launch_local(session, cwd),
                    Err(why) => {
                        session.exited = true;
                        session.failed = Some(why);
                    }
                }
                if key == panel.target.key {
                    cx.notify();
                }
            });
        }));
        session
    }

    /// Joins (or starts, unless `join`) the thread's terminal on its own server, in the thread's
    /// folder. The server keeps the shell and its scrollback; the first snapshot repaints the
    /// screen. `owed` is what is left of a Clear whose session went before it was carried out.
    fn start_remote_session(
        &self,
        key: &SessionKey,
        connection: Connection,
        join: bool,
        fresh: bool,
        owed: Option<Owed>,
        cx: &mut Context<'_, Self>,
    ) -> TerminalSession {
        let config = terminal_config(&settings::current(cx));
        let mut session = TerminalSession::empty(config, GridSize::default(), key.clone(), cx);
        let Some(thread_id) = key.thread.clone() else {
            session.exited = true;
            session.failed = Some("open a thread to use its terminal".to_owned());
            return session;
        };
        let input = attach_input(
            &thread_id,
            self.target.cwd.as_deref().filter(|_| !join),
            session.size.cols,
            session.size.rows,
        );
        let (ops_tx, ops_rx) = mpsc::unbounded_channel();
        let state = Arc::new(RemoteState::new(session.size));
        // A restart deletes the history itself. This comes before the reader hears a snapshot.
        match owed.filter(|_| !fresh) {
            Some(Owed::Clear(kept)) => {
                session.shared.owed().ask(kept);
                let _ = ops_tx.send(RemoteOp::Clear);
            }
            Some(Owed::Redraw(kept)) => {
                let mut owed = session.shared.owed();
                owed.kept = kept;
                owed.redraw = true;
                drop(owed);
                let _ = ops_tx.send(RemoteOp::Redraw);
            }
            None => {}
        }
        let reader = remote_reader(
            cx,
            connection.clone(),
            input,
            fresh,
            session.term.clone(),
            session.shared.clone(),
            state.clone(),
        );
        let writer = remote_writer(
            cx,
            connection.clone(),
            thread_id,
            session.shared.clone(),
            ops_rx,
            state.clone(),
        );
        session.remote = Some(RemoteLink {
            connection,
            ops: ops_tx,
            state,
            _reader: reader,
            _writer: writer,
        });
        session
    }

    fn handle_note(&mut self, key: &SessionKey, note: TermNote, cx: &mut Context<'_, Self>) {
        let Some(session) = self.sessions.get_mut(key) else {
            return;
        };
        match note {
            TermNote::Wakeup => {
                session.shared.dirty.store(false, Ordering::Release);
            }
            TermNote::Exited => {
                session.exited = true;
                session.reconnecting = false;
            }
            TermNote::Failed(why) => {
                session.exited = true;
                session.reconnecting = false;
                session.failed = Some(why);
            }
            TermNote::NotRunning => {
                session.exited = true;
                session.reconnecting = false;
                session.not_joined = true;
                session.failed = Some(NOT_RUNNING.to_owned());
            }
            TermNote::Joined => {
                session.joined = true;
                if *key == self.target.key {
                    self.serve_request();
                }
                return;
            }
            TermNote::Reconnecting => {
                session.reconnecting = true;
            }
            TermNote::Reconnected => {
                session.reconnecting = false;
            }
            TermNote::InputLost => {
                session.input_lost = true;
            }
            TermNote::Copy(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
        if *key == self.target.key {
            cx.notify();
        }
    }

    /// Sends keystrokes to the shell of the thread on screen. A remote terminal that is
    /// reconnecting takes no input: the keys are dropped, and the panel says so (nothing is
    /// buffered, so nothing runs by surprise after the shell is back).
    fn write_bytes(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let Some(session) = self.session_mut() else {
            return;
        };
        if session.exited || session.reconnecting || session.checking_folder {
            return;
        }
        session.input_lost = false;
        session.shared.answer().typed(&bytes);
        if let Some(link) = &session.remote {
            for chunk in write_chunks(&bytes) {
                let _ = link.ops.send(RemoteOp::Write(chunk));
            }
        } else if let Some(sender) = session.shared.sender.get() {
            let _ = sender.send(Msg::Input(Cow::Owned(bytes)));
        }
    }

    fn resize(&mut self, next: GridSize) {
        let Some(session) = self.session_mut() else {
            return;
        };
        if session.size == next {
            return;
        }
        session.size = next;
        session.term.lock().resize(next);
        if let Some(link) = &session.remote {
            link.state.set_size(next);
        }
        if !session.exited {
            if let Some(link) = &session.remote {
                let _ = link.ops.send(RemoteOp::Resize {
                    cols: next.cols,
                    rows: next.rows,
                });
            } else if let Some(sender) = session.shared.sender.get() {
                let _ = sender.send(Msg::Resize(next.window_size()));
            }
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<'_, Self>) {
        self.blink_on = true;
        let k = &event.keystroke;
        let m = k.modifiers;

        let command = if cfg!(target_os = "macos") {
            m.platform
        } else {
            m.control && m.shift
        };
        if command {
            match k.key.as_str() {
                "c" => {
                    if let Some(session) = self.session()
                        && let Some(text) = session.term.lock().selection_to_string()
                        && !text.is_empty()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.stop_propagation();
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.send_text(&text, cx);
                    }
                    cx.stop_propagation();
                }
                "a" => {
                    self.select_all(cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        let Some(session) = self.session() else {
            return;
        };
        if session.exited {
            return;
        }
        let mode = *session.term.lock().mode();
        let input = KeyInput {
            shift: m.shift,
            control: m.control,
            alt: m.alt,
            platform: m.platform,
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
        };
        match encode_terminal_key(&k.key, input) {
            TerminalKeyAction::Send(bytes) => {
                self.scroll_to_bottom();
                self.write_bytes(bytes);
                cx.stop_propagation();
            }
            TerminalKeyAction::ScrollPage(dir) => {
                let mut term = session.term.lock();
                term.scroll_display(if dir < 0 {
                    Scroll::PageUp
                } else {
                    Scroll::PageDown
                });
                drop(term);
                cx.notify();
                cx.stop_propagation();
            }
            TerminalKeyAction::Nothing => cx.stop_propagation(),
            TerminalKeyAction::Pass => {}
        }
    }

    fn send_text(&mut self, text: &str, cx: &mut Context<'_, Self>) {
        self.marked.clear();
        if text.is_empty() {
            cx.notify();
            return;
        }
        self.scroll_to_bottom();
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        self.write_bytes(normalized.into_bytes());
        cx.notify();
    }

    fn scroll_to_bottom(&self) {
        if let Some(session) = self.session() {
            let mut term = session.term.lock();
            if term.grid().display_offset() != 0 {
                term.scroll_display(Scroll::Bottom);
            }
        }
    }

    fn select_all(&mut self, cx: &mut Context<'_, Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let mut term = session.term.lock();
        let top = term.grid().topmost_line();
        let bottom = term.grid().bottommost_line();
        let last = term.grid().last_column();
        let mut selection = Selection::new(
            SelectionType::Simple,
            GridPoint::new(top, Column(0)),
            Side::Left,
        );
        selection.update(GridPoint::new(bottom, last), Side::Right);
        term.selection = Some(selection);
        drop(term);
        cx.notify();
    }

    fn cell_at(&self, position: Point<Pixels>, clamp: bool) -> Option<(usize, usize, Side)> {
        let at = self.drawn_at?;
        let size = self.session()?.size;
        map_point_to_cell(position, at, size, clamp)
    }

    fn grid_point(&self, col: usize, row: usize) -> Option<GridPoint> {
        let session = self.session()?;
        let offset = session.term.lock().grid().display_offset() as i32;
        Some(GridPoint::new(GridLine(row as i32 - offset), Column(col)))
    }

    fn mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus, cx);
        if event.button != MouseButton::Left {
            return;
        }
        let Some((col, row, side)) = self.cell_at(event.position, false) else {
            return;
        };
        let Some(grid_pt) = self.grid_point(col, row) else {
            return;
        };
        if let Some(session) = self.session() {
            let mut term = session.term.lock();
            match (
                event.click_count,
                event.modifiers.shift,
                term.selection.as_mut(),
            ) {
                (1, true, Some(selection)) => selection.update(grid_pt, side),
                (clicks, _, _) => {
                    let kind = match clicks {
                        2 => SelectionType::Semantic,
                        3.. => SelectionType::Lines,
                        _ => SelectionType::Simple,
                    };
                    term.selection = Some(Selection::new(kind, grid_pt, side));
                }
            }
        }
        self.selecting = true;
        cx.notify();
    }

    fn mouse_moved(&mut self, event: &MouseMoveEvent, cx: &mut Context<'_, Self>) {
        if !self.selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        let Some((col, row, side)) = self.cell_at(event.position, true) else {
            return;
        };
        let Some(grid_pt) = self.grid_point(col, row) else {
            return;
        };
        if let Some(session) = self.session()
            && let Some(selection) = session.term.lock().selection.as_mut()
        {
            selection.update(grid_pt, side);
        }
        cx.notify();
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<'_, Self>) {
        if event.button != MouseButton::Left || !self.selecting {
            return;
        }
        self.selecting = false;
        cx.notify();
    }

    fn scrolled(&mut self, event: &ScrollEvent, cx: &mut Context<'_, Self>) {
        let Some((term, cell_height)) = self
            .session()
            .map(|session| (session.term.clone(), session.size.cell_height))
        else {
            return;
        };
        let delta_lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / cell_height.max(1.0),
        };
        self.scroll_remainder += delta_lines;
        let whole = self.scroll_remainder.trunc() as i32;
        if whole != 0 {
            self.scroll_remainder -= whole as f32;
            term.lock().scroll_display(Scroll::Delta(whole));
            cx.notify();
        }
        cx.stop_propagation();
    }
}

impl Focusable for TerminalPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EntityInputHandler for TerminalPanel {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.marked.encode_utf16().collect();
        let clamped = range.start.min(utf16.len())..range.end.min(utf16.len());
        *adjusted = Some(clamped.clone());
        Some(String::from_utf16_lossy(&utf16[clamped]))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<UTF16Selection> {
        let end = self.marked.encode_utf16().count();
        Some(UTF16Selection {
            range: end..end,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<std::ops::Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        self.marked.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.send_text(text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.marked = new_text.to_owned();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(Bounds {
            origin: element_bounds.origin,
            size: size(px(8.0), px(18.0)),
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<'_, Self>) -> bool {
        self.session().is_some_and(|s| !s.exited)
    }
}

impl TerminalPanel {
    /// Clear and Restart, in one container that floats over the first row. Either gives the
    /// keyboard back to the terminal.
    fn render_actions(&self, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let button = |id: &'static str, ax_id: &'static str, label: &'static str, icon| {
            chrome::bar_button(id, &self.tokens, BarButtonState::Idle)
                .a11y_button(ax_id, label)
                .test_support()
                .conn_tooltip(label, &self.tokens)
                .child(chrome::bar_icon(
                    id,
                    icon,
                    &self.tokens,
                    BarButtonState::Idle,
                ))
        };
        chrome::bar_group(&self.tokens)
            .id("terminal-actions")
            .a11y(Role::Toolbar, "panel.terminal.toolbar", "Terminal toolbar")
            .test_support()
            // Output scrolls under it, so its fill is opaque. A press on it selects nothing there.
            .bg(chrome::bar_fill(&self.tokens))
            .block_mouse_except_scroll()
            .absolute()
            .top(px(chrome::BAR_INSET_PX))
            .right(px(chrome::BAR_INSET_PX))
            .child(
                button(
                    "terminal-clear-btn",
                    "panel.terminal.clear",
                    "Clear terminal",
                    "superhero/clean.svg",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.clear_terminal(cx);
                    this.focus(window, cx);
                })),
            )
            .child(
                button(
                    "terminal-restart-btn",
                    "panel.terminal.restart",
                    "Restart terminal",
                    "superhero/refresh.svg",
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.restart_session(cx);
                    this.focus(window, cx);
                })),
            )
    }
}

impl Render for TerminalPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let muted = to_hsla(self.tokens.muted_foreground);
        let focused = self.focus.is_focused(window);
        let entity = cx.entity();

        let machine = self.target.label.clone();
        let remote = self.target.remote;
        let waiting = self.waiting_for_connection();
        let status_banner = if waiting {
            Some(match &machine {
                Some(name) => format!("Connecting to {name}…"),
                None => "Connecting to this thread's machine…".to_owned(),
            })
        } else {
            self.session().and_then(|s| {
                if !s.exited {
                    // Quiet notes for a shell that is still there. Reconnecting never restarts it.
                    return if s.checking_folder {
                        Some("Checking this thread's folder…".to_owned())
                    } else if s.reconnecting {
                        Some(match &machine {
                            Some(name) => format!(
                                "Reconnecting to {name}… Typing is paused until the terminal is back."
                            ),
                            None => "Reconnecting… Typing is paused until the terminal is back."
                                .to_owned(),
                        })
                    } else if s.input_lost {
                        Some("Reconnected. The last keys you typed may not have reached the shell."
                            .to_owned())
                    } else {
                        None
                    };
                }
                Some(match &s.failed {
                    Some(why) if remote => format!("Terminal unavailable: {why}"),
                    Some(why) => format!("Shell failed to start: {why}"),
                    None => "Shell process exited.".to_owned(),
                })
            })
        };

        // The first terminal row centres on the floating actions: its top padding is their centre
        // line minus half a cell, so it follows the font size and line height.
        let cell_height = measure_font(window, cx, &settings::current(cx)).cell_height;
        let pad_top = terminal_pad_top(cell_height);
        let actions = self.render_actions(cx);
        // The machine is not drawn: only a screen reader hears it.
        let name = match &machine {
            Some(machine) => format!("Terminal on {machine}"),
            None if remote => "Terminal".to_owned(),
            None => "Terminal on this Mac".to_owned(),
        };

        v_flex()
            .id("terminal-panel")
            .a11y_group("panel.terminal", name)
            .test_support()
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Terminal")
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                }),
            )
            .child(
                div()
                    .flex_1()
                    .size_full()
                    .pl(px(TERMINAL_PAD_START_PX))
                    .pt(px(pad_top))
                    .pr(px(TERMINAL_PAD_END_PX))
                    .pb(px(TERMINAL_PAD_BOTTOM_PX))
                    .child(TerminalElement {
                        panel: entity,
                        focused,
                    }),
            )
            .child(actions)
            .when_some(status_banner, |el, msg| {
                el.child(
                    div()
                        .id("terminal-note")
                        .a11y(Role::Status, "panel.terminal.note", msg.clone())
                        .test_support()
                        .flex_none()
                        .px(px(16.0))
                        .py(px(8.0))
                        .border_t_1()
                        .border_color(chrome::bar_line(&self.tokens))
                        .text_size(px(13.0))
                        .line_height(px(20.0))
                        .text_color(muted)
                        .child(msg),
                )
            })
    }
}

fn resolve_cwd(workspace_root: Option<&str>) -> PathBuf {
    if let Some(root) = workspace_root
        && !root.is_empty()
    {
        let p = PathBuf::from(root);
        if p.is_dir() {
            return p;
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    PathBuf::from("/")
}

/// Starts the local shell of `session` in `cwd`, or ends the session with the reason.
fn launch_local(session: &mut TerminalSession, cwd: PathBuf) {
    match spawn_pty(session, cwd.clone()) {
        Ok(()) => session.launched_in = Some(cwd),
        Err(err) => {
            session.exited = true;
            session.failed = Some(err.to_string());
        }
    }
}

fn spawn_pty(session: &mut TerminalSession, cwd: PathBuf) -> std::io::Result<()> {
    let shell_path = std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/'))
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh".to_owned()
            } else {
                "/bin/sh".to_owned()
            }
        });
    let mut env = std::collections::HashMap::new();
    env.insert("TERM".to_owned(), "xterm-256color".to_owned());
    env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
    env.insert("TERM_PROGRAM".to_owned(), "Conn".to_owned());
    if std::env::var("LANG").map_or(true, |v| v.is_empty()) {
        env.insert("LANG".to_owned(), "en_US.UTF-8".to_owned());
    }

    let options = tty::Options {
        shell: Some(tty::Shell::new(shell_path, vec!["-l".to_owned()])),
        working_directory: Some(cwd),
        drain_on_exit: true,
        env,
        #[cfg(target_os = "windows")]
        escape_args: false,
    };

    let pty = tty::new(&options, session.size.window_size(), 0)?;
    #[cfg(unix)]
    {
        session.child_pid = Some(pty.child().id() as i32);
    }

    let event_loop = EventLoop::new(
        session.term.clone(),
        Listener(session.shared.clone()),
        WatchedPty::new(pty, session.shared.clone())?,
        true,
        false,
    )?;
    let _ = session.shared.sender.set(event_loop.channel());
    let _reader = event_loop.spawn();
    Ok(())
}

// ---------------------------------------------------------------- Clear

/// Has a shell clear its screen and draw its prompt again, with what is typed on it.
const FORM_FEED: &str = "\x0c";

/// Looks for the shell's answer to the form feed in the output that follows a Clear.
///
/// The shell clears the screen, and Alacritty moves a cleared screen into the scrollback, the row
/// Clear kept with it. So that one clear becomes an erase, which moves nothing. It is the shell's
/// only while nothing new is on the screen: until then the output may echo what was typed, and
/// style and edit the row. Anything else, such as other text, a line feed or a cursor that leaves
/// the row, comes from a program, whose clear moves the screen into the scrollback as ever.
#[derive(Default)]
struct ClearAnswer {
    awaited: bool,
    /// What was typed since the last key that is no text. Its echo can be late.
    typed: Vec<u8>,
    /// The text since the output last moved in the row.
    text: Vec<u8>,
    /// The cursor just went to the first cell, as a shell has it do before it clears the screen.
    home: bool,
    escape: Escape,
}

/// How far the output is in an escape sequence.
#[derive(Default)]
enum Escape {
    #[default]
    None,
    Started,
    Charset,
    /// `ESC [` and the parameters so far.
    Csi(Vec<u8>),
    /// `ESC ]`, and whether an escape that may end it was last.
    Osc(bool),
}

/// What a byte of the output means for the answer.
enum Heard {
    Nothing,
    Answer,
    Other,
}

/// More typed text than this is a paste, whose echo does not wait for a Clear.
const TYPED_BYTES: usize = 4096;

/// What stands in for the last byte of `ESC [ 2 J`: it drops the sequence so far, then erases from
/// the cursor on. The cursor is in the first cell.
const ERASE_FROM_HOME: &[u8] = b"\x18\x1b[J";
/// The same with the cursor elsewhere in the row Clear kept, the first one: the row up to the
/// cursor goes too. Neither moves the cursor or replaces the one a program saved.
const ERASE_AROUND: &[u8] = b"\x18\x1b[1J\x1b[J";

impl ClearAnswer {
    fn await_it(&mut self, awaited: bool) {
        *self = Self {
            awaited,
            typed: std::mem::take(&mut self.typed),
            ..Self::default()
        };
    }

    fn typed(&mut self, input: &[u8]) {
        if input == FORM_FEED.as_bytes() {
            return;
        }
        let text = input.iter().rposition(|byte| is_control(*byte));
        if text.is_some() {
            self.typed.clear();
        }
        self.typed
            .extend_from_slice(&input[text.map_or(0, |at| at + 1)..]);
        let excess = self.typed.len().saturating_sub(TYPED_BYTES);
        self.typed.drain(..excess);
    }

    /// The output as the emulator gets it.
    fn pass<'a>(&mut self, output: &'a [u8]) -> Cow<'a, [u8]> {
        if !self.awaited {
            return Cow::Borrowed(output);
        }
        for (at, &byte) in output.iter().enumerate() {
            match self.hear(byte) {
                Heard::Nothing => {}
                Heard::Other => {
                    self.await_it(false);
                    break;
                }
                Heard::Answer => {
                    let erase = if self.home {
                        ERASE_FROM_HOME
                    } else {
                        ERASE_AROUND
                    };
                    self.await_it(false);
                    return Cow::Owned([&output[..at], erase, &output[at + 1..]].concat());
                }
            }
        }
        Cow::Borrowed(output)
    }

    fn hear(&mut self, byte: u8) -> Heard {
        let (escape, heard) = match std::mem::take(&mut self.escape) {
            Escape::None => match byte {
                b'\x1b' => (Escape::Started, Heard::Nothing),
                b'\x07' => (Escape::None, Heard::Nothing),
                b'\r' | b'\x08' if !self.home => {
                    self.text.clear();
                    (Escape::None, Heard::Nothing)
                }
                _ => (Escape::None, self.hear_text(byte)),
            },
            Escape::Started => match byte {
                b'[' => (Escape::Csi(Vec::new()), Heard::Nothing),
                b']' => (Escape::Osc(false), Heard::Nothing),
                b'(' | b')' => (Escape::Charset, Heard::Nothing),
                b'=' | b'>' => (Escape::None, Heard::Nothing),
                _ => (Escape::None, Heard::Other),
            },
            Escape::Charset => (Escape::None, Heard::Nothing),
            Escape::Csi(mut params) => match byte {
                0x20..=0x3f if params.len() < 64 => {
                    params.push(byte);
                    (Escape::Csi(params), Heard::Nothing)
                }
                _ => (Escape::None, self.hear_sequence(&params, byte)),
            },
            Escape::Osc(ending) => match byte {
                b'\x07' => (Escape::None, Heard::Nothing),
                b'\\' if ending => (Escape::None, Heard::Nothing),
                _ => (Escape::Osc(byte == b'\x1b'), Heard::Nothing),
            },
        };
        self.escape = escape;
        heard
    }

    fn hear_text(&mut self, byte: u8) -> Heard {
        if self.home || is_control(byte) {
            return Heard::Other;
        }
        self.text.push(byte);
        let blank = self.text.iter().all(|byte| *byte == b' ');
        let echo = self
            .typed
            .windows(self.text.len())
            .any(|typed| typed == self.text);
        if blank || echo {
            Heard::Nothing
        } else {
            Heard::Other
        }
    }

    fn hear_sequence(&mut self, params: &[u8], last: u8) -> Heard {
        let in_row = match last {
            b'J' if params == b"2" => return Heard::Answer,
            b'H' | b'f' if matches!(params, b"" | b";" | b"1" | b"1;1") => {
                self.home = true;
                return Heard::Nothing;
            }
            b'm' => return Heard::Nothing,
            b'h' | b'l' => {
                // Application cursor, wrapping, the cursor's look, focus reports, bracketed paste
                // and synchronized output leave the screen alone.
                let modes: [&[u8]; 7] =
                    [b"?1", b"?7", b"?12", b"?25", b"?1004", b"?2004", b"?2026"];
                return if modes.contains(&params) {
                    Heard::Nothing
                } else {
                    Heard::Other
                };
            }
            b'J' => matches!(params, b"" | b"0"),
            _ => b"KCDGPX@ncqu".contains(&last),
        };
        if !in_row || self.home {
            return Heard::Other;
        }
        self.text.clear();
        Heard::Nothing
    }
}

fn is_control(byte: u8) -> bool {
    byte < b' ' || byte == 0x7f
}

/// A local shell's PTY, whose output passes [`ClearAnswer`].
struct WatchedPty {
    pty: tty::Pty,
    output: WatchedOutput,
}

struct WatchedOutput {
    file: File,
    shared: Arc<SharedState>,
}

impl WatchedPty {
    fn new(pty: tty::Pty, shared: Arc<SharedState>) -> std::io::Result<Self> {
        let file = pty.file().try_clone()?;
        let output = WatchedOutput { file, shared };
        Ok(Self { pty, output })
    }
}

impl Read for WatchedOutput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // The output grows at most once, by less than what stands in.
        let room = buf.len().saturating_sub(ERASE_AROUND.len());
        if room == 0 {
            return self.file.read(buf);
        }
        let got = self.file.read(&mut buf[..room])?;
        let passed = match self.shared.answer().pass(&buf[..got]) {
            Cow::Borrowed(_) => return Ok(got),
            Cow::Owned(passed) => passed,
        };
        buf[..passed.len()].copy_from_slice(&passed);
        Ok(passed.len())
    }
}

impl tty::EventedReadWrite for WatchedPty {
    type Reader = WatchedOutput;
    type Writer = File;

    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        interest: PollEvent,
        mode: PollMode,
    ) -> std::io::Result<()> {
        // SAFETY: the caller keeps `self`, and so the PTY it owns, for as long as it is registered.
        unsafe { self.pty.register(poll, interest, mode) }
    }

    fn reregister(
        &mut self,
        poll: &Arc<Poller>,
        interest: PollEvent,
        mode: PollMode,
    ) -> std::io::Result<()> {
        self.pty.reregister(poll, interest, mode)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> std::io::Result<()> {
        self.pty.deregister(poll)
    }

    fn reader(&mut self) -> &mut WatchedOutput {
        &mut self.output
    }

    fn writer(&mut self) -> &mut File {
        self.pty.writer()
    }
}

impl tty::EventedPty for WatchedPty {
    fn next_child_event(&mut self) -> Option<tty::ChildEvent> {
        self.pty.next_child_event()
    }
}

impl OnResize for WatchedPty {
    fn on_resize(&mut self, size: WindowSize) {
        self.pty.on_resize(size);
    }
}

/// The Clears a server still has to carry out. Until it has, what it remembers of the terminal
/// holds what was cleared.
#[derive(Debug, Default)]
struct OwedClears {
    /// Clears not sent yet.
    unsent: usize,
    /// One is sent, and its answer is not here yet.
    in_flight: bool,
    /// Clears the stream has not told of yet (`cleared`). A server that drops a slow viewer's
    /// events for a new snapshot never tells.
    unheard: usize,
    /// The row the last Clear kept.
    kept: KeptRow,
    /// The server's history is empty, but the form feed that has the shell draw its prompt into it
    /// may not have reached the shell.
    redraw: bool,
}

/// What is left of a Clear when its session goes, for the terminal's next session. Each with the
/// row it kept.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Owed {
    /// All of it.
    Clear(KeptRow),
    /// Its form feed.
    Redraw(KeptRow),
}

/// The row Clear kept, as it was drawn: the prompt with what is typed on it, or the line a program
/// is at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct KeptRow {
    /// The one row that stays on the screen.
    text: String,
    /// The whole line, with the rows it wraps over.
    line: Vec<char>,
    /// Where the cursor stood in `line`.
    cursor: usize,
    /// How many columns a row had.
    columns: usize,
}

impl KeptRow {
    /// The row with the cursor. A full-screen program has none.
    fn of(term: &Term<Listener>) -> Self {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return Self::default();
        }
        let grid = term.grid();
        let mut first = grid.cursor.point.line;
        while first > grid.topmost_line() && wraps(grid, first - 1) {
            first -= 1;
        }
        let (mut line, _) = wrapped_line(grid, first);
        let cursor = cursor_in(grid, first);
        line.truncate(cursor.max(trimmed(&line).len()));
        Self {
            text: cursor_row(term),
            line,
            cursor,
            columns: grid.columns(),
        }
    }

    /// Whether `row`, a line of a replay, shows this one again, by nothing but what is drawn.
    /// `cursor` is the replay's, when it stands in `row`. `cleared` says that the screen was
    /// cleared since. That is no proof by itself, but a shell does it before it draws its prompt
    /// anew: without the output that shared its row, and with a new right prompt.
    fn shows_in(&self, row: &[char], cursor: Option<usize>, cleared: bool) -> bool {
        let row = trimmed(row);
        let line = trimmed(&self.line);
        if line.is_empty() || row == line {
            return !line.is_empty();
        }
        let behind = trimmed(&self.line[self.cursor..]);
        (0..self.cursor).any(|start| {
            // Output shares the row up to where the prompt starts: in the middle of a word, with a
            // row of its own, or behind a blank. There it takes a prompt to tell it from what is
            // typed.
            let shared = start > 0;
            let before = &self.line[start..self.cursor];
            let starts = before[0] != ' '
                && (start % self.columns == 0
                    || self.line[start - 1] != ' '
                    || has_prompt_sign(before));
            if shared && !(cleared && starts) {
                return false;
            }
            let Some(rest) = strip_start(row, before) else {
                return false;
            };
            let words = trimmed(before)
                .iter()
                .skip_while(|c| **c == ' ')
                .any(|c| *c == ' ');
            if rest == behind {
                // One word behind other output is a bare prompt, with the cursor behind it.
                // Otherwise it is only the end of what was typed.
                let bare = has_prompt_sign(before) && cursor == Some(before.len());
                return !shared || words || bare;
            }
            if shared && !words {
                return false;
            }
            // Another right prompt stands apart from the text it follows.
            let gap = behind.windows(2).position(|pair| pair == [' ', ' ']);
            let text = &behind[..gap.unwrap_or(behind.len())];
            let apart = rest
                .strip_prefix(text)
                .is_some_and(|after| after.first().is_none_or(|c| *c == ' '));
            // Keys whose echo came after Clear stand at the cursor.
            let in_word = words && before.last() != Some(&' ');
            let typed = rest.ends_with(behind)
                && (in_word && behind.is_empty()
                    || cleared
                        && (words || before.last() == Some(&' '))
                        && cursor.is_some_and(|at| at > before.len()));
            cleared && apart || typed
        })
    }
}

/// Whether a word of `text` ends as a prompt does: in `$`, `%`, `#`, `>` or a symbol such as `❯`.
fn has_prompt_sign(text: &[char]) -> bool {
    let sign =
        |c: char| matches!(c, '$' | '%' | '#' | '>') || !c.is_ascii() && !c.is_alphanumeric();
    text.iter()
        .enumerate()
        .any(|(at, c)| sign(*c) && text.get(at + 1).is_none_or(|next| *next == ' '))
}

fn trimmed(row: &[char]) -> &[char] {
    let end = row.iter().rposition(|c| *c != ' ').map_or(0, |at| at + 1);
    &row[..end]
}

/// What follows `start` in `row`, whose end is blank.
fn strip_start<'a>(row: &'a [char], start: &[char]) -> Option<&'a [char]> {
    let shown = row.len().min(start.len());
    let blank = start[shown..].iter().all(|c| *c == ' ');
    (blank && row[..shown] == start[..shown]).then(|| &row[shown..])
}

fn wraps(grid: &Grid<Cell>, line: GridLine) -> bool {
    grid[line][grid.last_column()]
        .flags
        .contains(Flags::WRAPLINE)
}

/// The text of the line that starts with row `first`, and the row after it.
fn wrapped_line(grid: &Grid<Cell>, first: GridLine) -> (Vec<char>, GridLine) {
    let mut text = Vec::new();
    let mut line = first;
    loop {
        text.extend(row_text(grid, line).chars());
        line += 1;
        if line > grid.bottommost_line() || !wraps(grid, line - 1) {
            return (text, line);
        }
    }
}

/// Where the cursor stands in the line that starts with row `first`.
fn cursor_in(grid: &Grid<Cell>, first: GridLine) -> usize {
    let cursor = &grid.cursor;
    (cursor.point.line - first).0 as usize * grid.columns()
        + cursor.point.column.0
        + usize::from(cursor.input_needs_wrap)
}

/// Whether the terminal shows the row Clear kept again.
fn shows_kept_row(grid: &Grid<Cell>, kept: &KeptRow, cleared: bool) -> bool {
    let mut first = grid.topmost_line();
    while first <= grid.bottommost_line() {
        let (row, next) = wrapped_line(grid, first);
        let here = (first..next).contains(&grid.cursor.point.line);
        let cursor = here.then(|| cursor_in(grid, first));
        if kept.shows_in(&row, cursor, cleared) {
            return true;
        }
        first = next;
    }
    false
}

/// What a snapshot holds, by the Clears that are owed when it arrives.
#[derive(Debug, PartialEq, Eq)]
enum Remembered {
    /// Nothing that was cleared.
    Fresh,
    /// What a Clear not sent yet will clear.
    Stale,
    /// Either: a Clear is on its way, or its answer overtook the stream. Only a new attach tells.
    InDoubt,
}

impl OwedClears {
    fn ask(&mut self, kept: KeptRow) {
        self.unsent += 1;
        self.unheard += 1;
        self.kept = kept;
    }

    fn send(&mut self) {
        self.unsent = self.unsent.saturating_sub(1);
        self.in_flight = true;
    }

    /// The one sent came to an end. One whose connection went is to be sent again, unless the
    /// stream told that it was carried out. Returns whether it was.
    fn settle(&mut self, answered: bool) -> bool {
        self.in_flight = false;
        let carried_out = answered || self.unheard == 0;
        if carried_out {
            self.redraw = true;
        } else {
            self.unsent += 1;
        }
        carried_out
    }

    fn rest(&mut self) -> Option<Owed> {
        if self.in_flight {
            self.settle(false);
        }
        if self.any() {
            Some(Owed::Clear(self.kept.clone()))
        } else {
            self.redraw.then(|| Owed::Redraw(self.kept.clone()))
        }
    }

    fn heard(&mut self) {
        self.unheard = self.unheard.saturating_sub(1);
    }

    fn any(&self) -> bool {
        self.unsent > 0 || self.in_flight
    }

    /// A new attach starts. Its snapshot is from after every Clear the server has answered.
    fn attach(&mut self) {
        if !self.any() {
            self.unheard = 0;
        }
    }

    fn snapshot(&self) -> Remembered {
        if self.unsent > 0 {
            Remembered::Stale
        } else if self.in_flight || self.unheard > 0 {
            Remembered::InDoubt
        } else {
            Remembered::Fresh
        }
    }
}

/// Clears the screen and the scrollback. The row with the cursor moves to the top: it is the
/// prompt with what is typed on it, or the line a program is at, and not every program draws it
/// again. A shell does, and then what it shares its row with goes too.
fn clear_screen(term: &mut Term<Listener>, shared: &SharedState) {
    let full_screen = term.mode().contains(TermMode::ALT_SCREEN);
    if full_screen {
        // The lines to clear are behind the full-screen program, whose screen stays.
        let screen = term.grid().clone();
        term.swap_alt();
        clear_grid(term.grid_mut());
        // Nobody types on the row the program was started from.
        wipe_kept_row(term.grid_mut());
        term.swap_alt();
        *term.grid_mut() = screen;
    } else {
        clear_grid(term.grid_mut());
        term.selection = None;
    }
    shared.answer().await_it(!full_screen);
}

/// Clears the one row [`clear_grid`] leaves.
fn wipe_kept_row(grid: &mut Grid<Cell>) {
    let template = std::mem::take(&mut grid.cursor.template);
    grid.reset_region(..=GridLine(0));
    grid.cursor.template = template;
    grid.cursor.point.column = Column(0);
    grid.cursor.input_needs_wrap = false;
}

/// The text of the row with the cursor.
fn cursor_row(term: &Term<Listener>) -> String {
    let row = row_text(term.grid(), term.grid().cursor.point.line);
    row.trim_end().to_owned()
}

/// Clears `grid` but for the row with the cursor.
fn clear_grid(grid: &mut Grid<Cell>) {
    let line = grid.cursor.point.line;
    // Cleared rows have no colour, whatever the program prints in.
    let template = std::mem::take(&mut grid.cursor.template);
    if line < grid.bottommost_line() {
        grid.reset_region(line + 1..);
    }
    let rows = GridLine(0)..GridLine(grid.screen_lines() as i32);
    grid.scroll_up(&rows, line.0 as usize);
    grid.cursor.template = template;
    grid.cursor.point.line = GridLine(0);
    grid.saved_cursor.point.line = (grid.saved_cursor.point.line - line.0).max(GridLine(0));
    // Its text no longer goes on in the next row.
    let last = grid.last_column();
    grid[GridLine(0)][last].flags.remove(Flags::WRAPLINE);
    grid.clear_history();
}

fn row_text(grid: &Grid<Cell>, line: GridLine) -> String {
    let row = &grid[line];
    (0..grid.columns()).map(|col| row[Column(col)].c).collect()
}

// ---------------------------------------------------------------- terminal on the thread's server

/// What one `terminal.attach` event did to the screen.
#[derive(Debug, Default, PartialEq, Eq)]
struct RemoteOutcome {
    /// The server has the terminal: writes and resizes may go out now.
    ready: bool,
    /// The screen changed.
    redraw: bool,
    /// The snapshot may be from before a Clear and does not show. A new attach brings one that is
    /// not.
    again: bool,
    /// The shell ended or the server refused it.
    end: Option<RemoteEnd>,
}

#[derive(Debug, PartialEq, Eq)]
enum RemoteEnd {
    Exited,
    Failed(String),
}

/// Replaces the screen with what the server remembers of the terminal. What an owed Clear is to
/// clear goes before anyone sees it.
fn replace_screen(
    term: &FairMutex<Term<Listener>>,
    shared: &SharedState,
    processor: &mut AnsiProcessor,
    history: &str,
) {
    let mut term = term.lock();
    shared.answer().await_it(false);
    // An update a program left open would hold back what follows, and show it later.
    processor.stop_sync(&mut *term);
    // RIS resets the emulator, then the scrollback goes (`ESC [ 3 J`).
    processor.advance(&mut *term, b"\x1bc\x1b[3J");
    processor.advance(&mut *term, history.as_bytes());
    processor.stop_sync(&mut *term);
    let mut owed = shared.owed();
    if owed.snapshot() == Remembered::Stale {
        clear_screen(&mut term, shared);
        // The row with the cursor stays only as it showed already.
        if !term.mode().contains(TermMode::ALT_SCREEN) && cursor_row(&term) != owed.kept.text {
            wipe_kept_row(term.grid_mut());
        }
    } else if owed.redraw {
        // The form feed may have reached the shell and only its answer got lost. Another one would
        // leave a second prompt, and none would leave the prompt out for good.
        let cleared = history.contains("\x1b[2J");
        owed.redraw = !shows_kept_row(term.grid(), &owed.kept, cleared);
    }
}

/// Feeds one event of the terminal's stream into the emulator.
fn apply_remote_event(
    term: &FairMutex<Term<Listener>>,
    shared: &SharedState,
    processor: &mut AnsiProcessor,
    event: TerminalAttachStreamEvent,
) -> RemoteOutcome {
    use conn_contract::TerminalSessionStatus as Status;
    match event {
        TerminalAttachStreamEvent::Snapshot(_) | TerminalAttachStreamEvent::Restarted(_)
            if shared.owed().snapshot() == Remembered::InDoubt =>
        {
            RemoteOutcome {
                again: true,
                ..RemoteOutcome::default()
            }
        }
        TerminalAttachStreamEvent::Snapshot(event) => {
            let snapshot = event.snapshot;
            replace_screen(term, shared, processor, &snapshot.history);
            let end = match snapshot.status {
                Status::Exited => Some(RemoteEnd::Exited),
                Status::Error => {
                    Some(RemoteEnd::Failed(snapshot.error.unwrap_or_else(|| {
                        "the terminal failed to start".to_owned()
                    })))
                }
                Status::Starting | Status::Running => None,
            };
            RemoteOutcome {
                ready: true,
                redraw: true,
                again: false,
                end,
            }
        }
        TerminalAttachStreamEvent::Restarted(event) => {
            replace_screen(term, shared, processor, &event.snapshot.history);
            RemoteOutcome {
                ready: true,
                redraw: true,
                again: false,
                end: None,
            }
        }
        TerminalAttachStreamEvent::Output(event) => {
            let mut term = term.lock();
            let output = shared.answer().pass(event.data.as_bytes());
            processor.advance(&mut *term, &output);
            RemoteOutcome {
                redraw: true,
                ..RemoteOutcome::default()
            }
        }
        TerminalAttachStreamEvent::Cleared(_) => {
            shared.owed().heard();
            let mut term = term.lock();
            processor.stop_sync(&mut *term);
            clear_screen(&mut term, shared);
            RemoteOutcome {
                redraw: true,
                ..RemoteOutcome::default()
            }
        }
        TerminalAttachStreamEvent::Exited(_) | TerminalAttachStreamEvent::Closed(_) => {
            RemoteOutcome {
                end: Some(RemoteEnd::Exited),
                ..RemoteOutcome::default()
            }
        }
        TerminalAttachStreamEvent::Error(event) => RemoteOutcome {
            end: Some(RemoteEnd::Failed(event.message)),
            ..RemoteOutcome::default()
        },
        _ => RemoteOutcome::default(),
    }
}

/// Reads the thread's terminal from its server into `term` until the session is dropped or the
/// shell ends. When the connection drops it attaches to the same terminal again (see below).
fn remote_reader(
    cx: &Context<'_, TerminalPanel>,
    connection: Connection,
    input: conn_contract::TerminalAttachInput,
    fresh: bool,
    term: Arc<FairMutex<Term<Listener>>>,
    shared: Arc<SharedState>,
    state: Arc<RemoteState>,
) -> Task<()> {
    let executor = cx.background_executor().clone();
    cx.background_executor().spawn(async move {
        if fresh {
            // A restart ends the old shell first, so the attach below starts a new one.
            let _ = connection
                .call_json(
                    "terminal.close",
                    serde_json::json!({
                        "threadId": input.thread_id,
                        "terminalId": input.terminal_id,
                        "deleteHistory": true,
                    }),
                )
                .await;
        }
        let mut processor = AnsiProcessor::new();
        let wake = Listener(shared.clone());
        let mut asked = input;
        let mut lost = false;
        let mut failures = 0u32;
        let mut refusals = 0u32;
        loop {
            // Every attach joins the same terminal id; the server keeps the shell running and
            // answers with a snapshot that repaints the screen. The size is the one now.
            let mut input = asked.clone();
            let (cols, rows) = state.cols_rows();
            input.cols = Some(i64::from(cols));
            input.rows = Some(i64::from(rows));
            let Ok(payload) = serde_json::to_value(&input) else {
                return;
            };
            shared.owed().attach();
            let (stream, mut events) = connection.stream_json("terminal.attach", payload);
            let started = Instant::now();
            let mut ended = false;
            let mut heard = false;
            let mut again = false;
            while let Some(raw) = events.recv().await {
                heard = true;
                let Ok(event) = serde_json::from_value::<TerminalAttachStreamEvent>(raw) else {
                    continue;
                };
                let outcome = apply_remote_event(&term, &shared, &mut processor, event);
                if outcome.again {
                    again = true;
                    break;
                }
                if outcome.ready {
                    // The shell is there. Without a folder a later attach only joins it: a server
                    // that lost it meanwhile starts no other behind the user's back.
                    if asked.cwd.take().is_some() || !*state.online.borrow() {
                        let _ = shared.notes.send(TermNote::Joined);
                    }
                    state.online.send_replace(true);
                    if lost {
                        lost = false;
                        let _ = shared.notes.send(TermNote::Reconnected);
                    }
                }
                if outcome.redraw {
                    wake.send_event(TermEvent::Wakeup);
                }
                match outcome.end {
                    Some(RemoteEnd::Exited) => {
                        let _ = shared.notes.send(TermNote::Exited);
                        ended = true;
                    }
                    Some(RemoteEnd::Failed(why)) => {
                        let _ = shared.notes.send(TermNote::Failed(why));
                        ended = true;
                    }
                    None => {}
                }
                if ended {
                    break;
                }
            }
            if ended {
                return;
            }
            if again {
                // The shell is there. The Clear on its way settles first, then the next snapshot
                // tells what there is.
                connection.cancel_stream(stream);
                asked.cwd = None;
                state.online.send_replace(false);
                let mut clearing = state.clearing.subscribe();
                if clearing.wait_for(|on| !*on).await.is_err() {
                    return;
                }
                if !shared.owed().any() {
                    continue;
                }
                // It is still owed, so the connection went under it.
            }
            // Without a folder the server only joins. When it has no such terminal the stream ends
            // before any event. So does a connection that drops just then, but not every time.
            refusals = if heard { 0 } else { refusals + 1 };
            if asked.cwd.is_none() && refusals >= JOIN_ATTEMPTS {
                let _ = shared.notes.send(TermNote::NotRunning);
                return;
            }
            // The stream ended without the shell ending: `conn-client` drops its streams when
            // the WebSocket drops, and does not resume the ones started by `stream_json`. The
            // shell is still there, so attach again. A stream started while the socket is
            // down waits for the reconnect. Never restart or close the terminal here.
            state.online.send_replace(false);
            lost = true;
            let _ = shared.notes.send(TermNote::Reconnecting);
            if started.elapsed() >= REATTACH_STABLE {
                failures = 0;
            }
            executor.timer(reattach_delay(failures)).await;
            failures = failures.saturating_add(1);
        }
    })
}

/// How many joins in a row must end without a word before the terminal counts as not running.
const JOIN_ATTEMPTS: u32 = 3;

/// Why a terminal nobody here started shows nothing.
const NOT_RUNNING: &str = "it is not running. Restart opens a new one.";

/// How long an attach must live before the next one starts with the shortest delay again.
const REATTACH_STABLE: Duration = Duration::from_secs(10);

/// How long to wait before attaching again after `failures` quick failures in a row.
fn reattach_delay(failures: u32) -> Duration {
    const BASE_MS: u64 = 250;
    const MAX_MS: u64 = 5_000;
    Duration::from_millis((BASE_MS << failures.min(5)).min(MAX_MS))
}

/// Sends the session's input, resizes and clears to the server in order, while it has the
/// terminal attached. During a reconnect the requests wait and go out after the next attach.
fn remote_writer(
    cx: &Context<'_, TerminalPanel>,
    connection: Connection,
    thread_id: String,
    shared: Arc<SharedState>,
    mut ops: mpsc::UnboundedReceiver<RemoteOp>,
    state: Arc<RemoteState>,
) -> Task<()> {
    let mut online = state.online.subscribe();
    cx.background_executor().spawn(async move {
        let session = serde_json::json!({
            "threadId": thread_id,
            "terminalId": DEFAULT_TERMINAL_ID,
        });
        while let Some(op) = ops.recv().await {
            if online.wait_for(|up| *up).await.is_err() {
                return;
            }
            let mut payload = session.clone();
            let (tag, input) = match op {
                RemoteOp::Write(data) => ("terminal.write", Some(data)),
                RemoteOp::Resize { cols, rows } => {
                    payload["cols"] = cols.into();
                    payload["rows"] = rows.into();
                    ("terminal.resize", None)
                }
                RemoteOp::Clear => {
                    // What a dropping connection swallowed goes out again with the next attach,
                    // or with the next session when this one ends first. The form feed goes on its
                    // own: a second Clear would take what was printed since the first.
                    loop {
                        shared.owed().send();
                        state.clearing.send_replace(true);
                        let cleared = connection
                            .call_json("terminal.clear", payload.clone())
                            .await;
                        let answered = !connection_lost(&cleared);
                        let carried_out = shared.owed().settle(answered);
                        state.clearing.send_replace(false);
                        if carried_out {
                            break;
                        }
                        if !attached_again(&mut online).await {
                            return;
                        }
                    }
                    if !redraw_on_server(&connection, payload, &shared, &mut online).await {
                        return;
                    }
                    continue;
                }
                RemoteOp::Redraw => {
                    if !redraw_on_server(&connection, payload, &shared, &mut online).await {
                        return;
                    }
                    continue;
                }
            };
            if let Some(data) = input {
                payload["data"] = data.into();
            }
            // A failed write is not a dead terminal: the connection may have dropped under it.
            // The attach stream tells whether the shell ended. Keep the screen and say that
            // the last keys may be missing.
            if connection.call_json(tag, payload).await.is_err() && tag == "terminal.write" {
                let _ = shared.notes.send(TermNote::InputLost);
            }
        }
    })
}

/// Whether a request may not have reached the server because its connection went.
fn connection_lost<T>(answer: &Result<T, ClientError>) -> bool {
    matches!(
        answer,
        Err(ClientError::Connection(_) | ClientError::Closed)
    )
}

/// Sends the form feed until the server has it, or a snapshot shows that the shell got it. False
/// when the session ends first; the next one goes on with it.
async fn redraw_on_server(
    connection: &Connection,
    mut session: serde_json::Value,
    shared: &SharedState,
    online: &mut watch::Receiver<bool>,
) -> bool {
    session["data"] = FORM_FEED.into();
    while shared.owed().redraw {
        let sent = connection
            .call_json("terminal.write", session.clone())
            .await;
        if !connection_lost(&sent) {
            shared.owed().redraw = false;
        } else if !attached_again(online).await {
            return false;
        }
    }
    true
}

/// Waits for the attach after the one the last request went out with. False when none comes.
async fn attached_again(online: &mut watch::Receiver<bool>) -> bool {
    online.changed().await.is_ok() && online.wait_for(|up| *up).await.is_ok()
}

/// Whether two optional connections are the same one.
fn same_connection(a: Option<&Connection>, b: Option<&Connection>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_connection(b),
        (None, None) => true,
        _ => false,
    }
}

// ---------------------------------------------------------------- custom GPUI element

struct TerminalElement {
    panel: Entity<TerminalPanel>,
    focused: bool,
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

enum CursorPaint {
    Block,
    Outline(Bounds<Pixels>, Hsla),
    Bar(Bounds<Pixels>, Hsla),
}

struct PrepaintedTerminal {
    backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<CursorPaint>,
    hitbox: Hitbox,
    cell_height: Pixels,
}

struct CellRun {
    column: usize,
    cells: usize,
    text: String,
    color: Rgb8,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    wide: bool,
}

impl CellRun {
    fn matches(
        &self,
        color: Rgb8,
        bold: bool,
        italic: bool,
        underline: bool,
        strike: bool,
    ) -> bool {
        !self.wide
            && self.color == color
            && self.bold == bold
            && self.italic == italic
            && self.underline == underline
            && self.strike == strike
    }
}

pub(crate) struct FontMetrics {
    pub(crate) font: Font,
    pub(crate) size: Pixels,
    pub(crate) cell_width: f32,
    pub(crate) cell_height: f32,
}

/// The terminal's cursor as Alacritty's default: Settings' shape and blink.
fn terminal_config(settings: &TerminalSettings) -> Config {
    Config {
        default_cursor_style: AnsiCursorStyle {
            shape: match settings.cursor_style {
                TerminalCursorStyle::Block => CursorShape::Block,
                TerminalCursorStyle::Bar => CursorShape::Beam,
                TerminalCursorStyle::Underline => CursorShape::Underline,
            },
            blinking: settings.cursor_blink,
        },
        ..Config::default()
    }
}

/// Measures the terminal font from Settings → Terminal. A cell is one glyph advance plus the
/// letter spacing wide, and the font size times the line height tall, each on the pixel grid.
pub(crate) fn measure_font(window: &Window, cx: &App, settings: &TerminalSettings) -> FontMetrics {
    let family: gpui_kit::SharedString = if settings.font_family.is_empty() {
        cx.theme().mono_font_family.clone()
    } else {
        settings.font_family.clone().into()
    };
    let mut f = font(family);
    f.weight = FontWeight(f32::from(settings.font_weight));
    let size = px(settings.font_size);
    let text = window.text_system();
    let id = text.resolve_font(&f);
    let advance = text
        .advance(id, size, 'W')
        .map(|s| f32::from(s.width))
        .unwrap_or(settings.font_size * 0.6);
    let scale = window.scale_factor();
    FontMetrics {
        font: f,
        size,
        cell_width: (((advance + settings.letter_spacing) * scale).round() / scale).max(1.0),
        cell_height: ((settings.cell_height() * scale).ceil() / scale).max(1.0),
    }
}

fn push_bg_run(
    row: usize,
    col: usize,
    cells: usize,
    color: Rgb8,
    out: &mut Vec<(usize, usize, usize, Rgb8)>,
) {
    if let Some(last) = out.last_mut()
        && last.0 == row
        && last.1 + last.2 == col
        && last.3 == color
    {
        last.2 += cells;
        return;
    }
    out.push((row, col, cells, color));
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintedTerminal;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> PrepaintedTerminal {
        let settings = settings::current(cx);
        let m = measure_font(window, cx, &settings);
        let (cw, ch) = (m.cell_width, m.cell_height);
        let grid = GridSize::fitting(bounds.size, cw, ch);
        let blink_active = settings.cursor_blink && self.focused;
        self.panel.update(cx, |p, cx| {
            p.apply_cursor_settings(&settings);
            p.sync_blink(blink_active, cx);
            p.resize(grid);
            p.drawn_at = Some(DrawnAt {
                origin: bounds.origin,
                cell_width: px(cw),
                cell_height: px(ch),
            });
        });

        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let cell_rect = |col: usize, row: usize, cells: usize| Bounds {
            origin: point(
                bounds.origin.x + px(cw * col as f32),
                bounds.origin.y + px(ch * row as f32),
            ),
            size: size(px(cw * cells as f32), px(ch)),
        };

        let panel = self.panel.read(cx);
        let palette = panel.palette.clone();
        let Some(session) = panel.session() else {
            return PrepaintedTerminal {
                backgrounds: Vec::new(),
                lines: Vec::new(),
                cursor: None,
                hitbox,
                cell_height: px(ch),
            };
        };

        let default_bg = palette.background;
        let term = session.term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let selection = content.selection;
        let cursor = content.cursor;
        let cursor_row = cursor.point.line.0 + offset;
        let cursor_visible = cursor.shape != CursorShape::Hidden
            && (0..i32::from(grid.rows)).contains(&cursor_row)
            && (!blink_active || panel.blink_on);
        let solid_cursor = cursor_visible && self.focused && cursor.shape == CursorShape::Block;
        let overrides = content.colors;

        let mut bg_cells: Vec<(usize, usize, usize, Rgb8)> = Vec::new();
        let mut runs: Vec<(usize, CellRun)> = Vec::new();

        for indexed in content.display_iter {
            let pt = indexed.point;
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let row = (pt.line.0 + offset) as usize;
            let col = pt.column.0;
            let wide = cell.flags.contains(Flags::WIDE_CHAR);
            let cells = if wide { 2 } else { 1 };

            let mut fg = palette.resolve_fg(cell.fg, cell.flags.contains(Flags::BOLD), overrides);
            let mut bg = palette.resolve(cell.bg, overrides);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = dim_rgb8(fg, bg);
            }
            let selected = selection.is_some_and(|s| {
                s.contains(pt) || (wide && s.contains(GridPoint::new(pt.line, pt.column + 1)))
            });
            if selected {
                bg = palette.selection;
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            if solid_cursor && pt == cursor.point {
                bg = palette.cursor;
                fg = default_bg;
            }
            if bg != default_bg {
                push_bg_run(row, col, cells, bg, &mut bg_cells);
            }

            let ch_char =
                if cell.c.is_control() || cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    ' '
                } else {
                    cell.c
                };
            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let underline = cell.flags.intersects(Flags::ALL_UNDERLINES);
            let strike = cell.flags.contains(Flags::STRIKEOUT);

            let can_extend = runs.last().is_some_and(|(r, run)| {
                *r == row
                    && run.column + run.cells == col
                    && run.matches(fg, bold, italic, underline, strike)
                    && !wide
            });
            if !can_extend {
                runs.push((
                    row,
                    CellRun {
                        column: col,
                        cells: 0,
                        text: String::new(),
                        color: fg,
                        bold,
                        italic,
                        underline,
                        strike,
                        wide,
                    },
                ));
            }
            if let Some((_, run)) = runs.last_mut() {
                run.text.push(ch_char);
                for extra in cell.zerowidth().into_iter().flatten() {
                    if !extra.is_control() {
                        run.text.push(*extra);
                    }
                }
                run.cells += cells;
            }
        }

        let backgrounds: Vec<(Bounds<Pixels>, Hsla)> = bg_cells
            .into_iter()
            .map(|(row, col, cells, color)| (cell_rect(col, row, cells), rgb8_to_hsla(color)))
            .collect();

        let cursor_hsla = rgb8_to_hsla(palette.cursor);
        let cursor_paint = if !cursor_visible {
            None
        } else if solid_cursor {
            Some(CursorPaint::Block)
        } else {
            let rect = cell_rect(cursor.point.column.0, cursor_row as usize, 1);
            match cursor.shape {
                CursorShape::Beam => Some(CursorPaint::Bar(
                    Bounds {
                        origin: rect.origin,
                        size: size(px(2.0), rect.size.height),
                    },
                    cursor_hsla,
                )),
                CursorShape::Underline => Some(CursorPaint::Bar(
                    Bounds {
                        origin: point(rect.origin.x, rect.origin.y + rect.size.height - px(2.0)),
                        size: size(rect.size.width, px(2.0)),
                    },
                    cursor_hsla,
                )),
                _ => Some(CursorPaint::Outline(rect, cursor_hsla)),
            }
        };
        drop(term);

        let mut lines = Vec::with_capacity(runs.len());
        for (row, run) in runs {
            if !run.underline && !run.strike && run.text.chars().all(|c| c == ' ') {
                continue;
            }
            let mut f = m.font.clone();
            if run.bold {
                f = f.bold();
            }
            if run.italic {
                f = f.italic();
            }
            let color = rgb8_to_hsla(run.color);
            let style = TextRun {
                font: f,
                color,
                underline: run.underline.then_some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: run.strike.then_some(StrikethroughStyle {
                    thickness: px(1.0),
                    color: Some(color),
                }),
                ..TextRun::default()
            };
            let force_width = (!run.wide).then_some(px(cw));
            let shaped =
                conn_ui::text::shape_single_line(window, run.text, m.size, style, force_width);
            lines.push((cell_rect(run.column, row, 1).origin, shaped));
        }

        PrepaintedTerminal {
            backgrounds,
            lines,
            cursor: cursor_paint,
            hitbox,
            cell_height: px(ch),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        prepainted: &mut PrepaintedTerminal,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for (rect, color) in &prepainted.backgrounds {
                window.paint_quad(fill(*rect, *color));
            }
            for (origin, line) in &prepainted.lines {
                let _ = line.paint(
                    *origin,
                    prepainted.cell_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            match &prepainted.cursor {
                Some(CursorPaint::Outline(rect, color)) => {
                    window.paint_quad(outline(*rect, *color, BorderStyle::Solid));
                }
                Some(CursorPaint::Bar(rect, color)) => {
                    window.paint_quad(fill(*rect, *color));
                }
                Some(CursorPaint::Block) | None => {}
            }
        });

        let focus = self.panel.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.panel.clone()),
            cx,
        );
        window.set_cursor_style(CursorStyle::IBeam, &prepainted.hitbox);

        let (panel, hitbox) = (self.panel.clone(), prepainted.hitbox.clone());
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                panel.update(cx, |p, cx| p.mouse_down(event, window, cx));
                cx.stop_propagation();
            }
        });
        let panel = self.panel.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                panel.update(cx, |p, cx| p.mouse_moved(event, cx));
            }
        });
        let panel = self.panel.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                panel.update(cx, |p, cx| p.mouse_up(event, cx));
            }
        });
        let (panel, hitbox) = (self.panel.clone(), prepainted.hitbox.clone());
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                panel.update(cx, |p, cx| p.scrolled(event, cx));
            }
        });
    }
}

/// Maps a window point to a `(col, row, Side)` cell inside the terminal viewport.
fn map_point_to_cell(
    position: Point<Pixels>,
    drawn_at: DrawnAt,
    grid: GridSize,
    clamp: bool,
) -> Option<(usize, usize, Side)> {
    let x = f32::from(position.x - drawn_at.origin.x);
    let y = f32::from(position.y - drawn_at.origin.y);
    let (w, h) = (
        f32::from(drawn_at.cell_width),
        f32::from(drawn_at.cell_height),
    );
    let (cols, rows) = (f32::from(grid.cols), f32::from(grid.rows));
    if !clamp && (x < 0.0 || y < 0.0 || x >= w * cols || y >= h * rows) {
        return None;
    }
    let col = (x / w).floor().clamp(0.0, (cols - 1.0).max(0.0));
    let row = (y / h).floor().clamp(0.0, (rows - 1.0).max(0.0));
    let side = if x - col * w < w / 2.0 {
        Side::Left
    } else {
        Side::Right
    };
    Some((col as usize, row as usize, side))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_row_centres_on_the_toolbar_centre_line() {
        // The actions are 28px high, 4px from the panel's top edge, so their centre is at 18px.
        for cell_height in [14.0_f32, 18.0, 19.5, 20.0, 23.0, 28.0] {
            let pad = terminal_pad_top(cell_height);
            assert_eq!(pad + cell_height / 2.0, 18.0, "cell height {cell_height}");
        }
        assert_eq!(terminal_pad_top(18.0), 9.0);
    }

    #[gpui_kit::test]
    fn a_parked_or_shown_live_local_shell_is_a_live_pty(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
        let tokens = Tokens::derive(&theme);
        let panel = cx.new(|cx| TerminalPanel::new(tokens, cx));
        let key = |thread: &str| SessionKey {
            environment: None,
            thread: Some(thread.to_owned()),
        };
        cx.update(|cx| {
            assert!(!panel.read(cx).has_live_local_pty(), "no session at all");
            panel.update(cx, |panel, cx| {
                panel.insert_session_for_test(key("ended"), true, cx);
            });
            assert!(!panel.read(cx).has_live_local_pty(), "an ended shell");
            panel.update(cx, |panel, cx| {
                panel.insert_session_for_test(key("parked-live"), false, cx);
            });
            assert!(panel.read(cx).has_live_local_pty(), "a parked live shell");
        });
    }

    #[test]
    fn only_a_live_local_shell_counts_as_a_live_pty() {
        assert!(local_pty_alive(false, false), "a running local shell");
        assert!(!local_pty_alive(true, false), "an ended local shell");
        assert!(!local_pty_alive(false, true), "a shell on the server");
        assert!(!local_pty_alive(true, true));
    }

    #[test]
    fn first_row_padding_never_drops_below_the_minimum() {
        assert_eq!(terminal_pad_top(28.0), TERMINAL_PAD_TOP_MIN_PX);
        assert_eq!(terminal_pad_top(28.5), TERMINAL_PAD_TOP_MIN_PX);
        assert_eq!(terminal_pad_top(48.0), TERMINAL_PAD_TOP_MIN_PX);
        assert_eq!(terminal_pad_top(200.0), TERMINAL_PAD_TOP_MIN_PX);
    }

    #[test]
    fn map_point_to_cell_resolves_cell_side_and_clamps_drags() {
        let drawn = DrawnAt {
            origin: point(px(16.0), px(20.0)),
            cell_width: px(8.0),
            cell_height: px(18.0),
        };
        let grid = GridSize {
            cols: 10,
            rows: 4,
            cell_width: 8.0,
            cell_height: 18.0,
        };
        assert_eq!(
            map_point_to_cell(point(px(10.0), px(25.0)), drawn, grid, false),
            None
        );
        assert_eq!(
            map_point_to_cell(point(px(17.0), px(21.0)), drawn, grid, false),
            Some((0, 0, Side::Left))
        );
        assert_eq!(
            map_point_to_cell(point(px(22.0), px(21.0)), drawn, grid, false),
            Some((0, 0, Side::Right))
        );
        assert_eq!(
            map_point_to_cell(
                point(px(16.0 + 3.0 * 8.0 + 2.0), px(20.0 + 2.0 * 18.0 + 5.0)),
                drawn,
                grid,
                false
            ),
            Some((3, 2, Side::Left))
        );
        // Drag outside bounds clamps cleanly to the edges.
        assert_eq!(
            map_point_to_cell(point(px(500.0), px(500.0)), drawn, grid, true),
            Some((9, 3, Side::Right))
        );
        assert_eq!(
            map_point_to_cell(point(px(-50.0), px(-50.0)), drawn, grid, true),
            Some((0, 0, Side::Left))
        );

        // The first and the last cell of every size and font, under the actions' padding.
        for (width, height) in [(332.0, 180.0), (640.0, 675.0), (1003.0, 851.0)] {
            for (cell_width, cell_height) in [(8.0, 18.0), (7.5, 14.0), (14.5, 34.0)] {
                let top = terminal_pad_top(cell_height);
                let area = size(
                    px(width - TERMINAL_PAD_START_PX - TERMINAL_PAD_END_PX),
                    px(height - top - TERMINAL_PAD_BOTTOM_PX),
                );
                let grid = GridSize::fitting(area, cell_width, cell_height);
                let drawn = DrawnAt {
                    origin: point(px(TERMINAL_PAD_START_PX), px(top)),
                    cell_width: px(cell_width),
                    cell_height: px(cell_height),
                };
                let (cols, rows) = (usize::from(grid.cols), usize::from(grid.rows));
                let end = point(
                    drawn.origin.x + px(cell_width * cols as f32),
                    drawn.origin.y + px(cell_height * rows as f32),
                );
                let case = format!("{width}x{height}, cells {cell_width}x{cell_height}");
                assert!(end.x <= px(width - TERMINAL_PAD_END_PX), "{case}");
                assert!(end.y <= px(height - TERMINAL_PAD_BOTTOM_PX), "{case}");
                let hit = |x: Pixels, y: Pixels, clamp| {
                    map_point_to_cell(point(x, y), drawn, grid, clamp)
                };
                let near = px(0.5);
                let (left, top) = (drawn.origin.x, drawn.origin.y);
                assert_eq!(
                    hit(left + near, top + near, false),
                    Some((0, 0, Side::Left)),
                    "{case}"
                );
                let last = Some((cols - 1, rows - 1, Side::Right));
                assert_eq!(hit(end.x - near, end.y - near, false), last, "{case}");
                // Past the last row or above the first there is no cell, only the end of a drag.
                assert_eq!(hit(end.x - near, end.y + near, false), None, "{case}");
                assert_eq!(hit(left + near, top - near, false), None, "{case}");
                assert_eq!(hit(end.x + near, end.y + near, true), last, "{case}");
            }
        }
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;
    use conn_contract::from_json;
    use serde_json::json;

    fn test_term() -> (Arc<FairMutex<Term<Listener>>>, Arc<SharedState>) {
        let (notes, _rx) = mpsc::unbounded_channel();
        let shared = Arc::new(SharedState::new(notes));
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &GridSize::default(),
            Listener(shared.clone()),
        )));
        (term, shared)
    }

    /// What Clear keeps of `row`, with the cursor behind it.
    fn kept(row: &str) -> KeptRow {
        kept_at(row, row.chars().count())
    }

    fn kept_at(row: &str, cursor: usize) -> KeptRow {
        KeptRow {
            text: row.trim_end().to_owned(),
            line: row.chars().collect(),
            cursor,
            columns: 80,
        }
    }

    fn event(value: serde_json::Value) -> TerminalAttachStreamEvent {
        from_json(value).expect("a terminal stream event")
    }

    fn first_row(term: &FairMutex<Term<Listener>>) -> String {
        let term = term.lock();
        (0..10)
            .map(|col| term.grid()[GridLine(0)][Column(col)].c)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn snapshot(history: &str, status: &str) -> serde_json::Value {
        json!({
            "type": "snapshot",
            "snapshot": {
                "threadId": "t", "terminalId": "term-1", "cwd": "/srv", "worktreePath": null,
                "status": status, "pid": 1, "history": history, "exitCode": null,
                "exitSignal": null, "label": "zsh", "updatedAt": "2026-11-26T10:00:00.000Z"
            }
        })
    }

    #[test]
    fn a_snapshot_and_output_reach_the_screen() {
        let (term, shared) = test_term();
        let mut processor = AnsiProcessor::new();
        let outcome = apply_remote_event(
            &term,
            &shared,
            &mut processor,
            event(snapshot("agent$ ", "running")),
        );
        assert!(outcome.ready && outcome.redraw && outcome.end.is_none());
        assert_eq!(first_row(&term), "agent$");
        let output = event(json!({
            "type": "output", "threadId": "t", "terminalId": "term-1", "data": "ls"
        }));
        let outcome = apply_remote_event(&term, &shared, &mut processor, output);
        assert!(outcome.redraw && !outcome.ready);
        assert_eq!(first_row(&term), "agent$ ls");
        // A later snapshot (a re-attach) replaces the screen instead of adding to it.
        apply_remote_event(
            &term,
            &shared,
            &mut processor,
            event(snapshot("fresh", "running")),
        );
        assert_eq!(first_row(&term), "fresh");
    }

    /// Another viewer's Clear arrives as `cleared`, and the shell's answer as output.
    #[test]
    fn a_cleared_event_and_a_reattach_bring_nothing_back() {
        let (term, shared) = test_term();
        let mut processor = AnsiProcessor::new();
        let mut hear = |value| {
            apply_remote_event(&term, &shared, &mut processor, event(value));
        };
        let old: String = (1..=40).map(|n| format!("old-{n}\r\n")).collect();
        let lines = || {
            let term = term.lock();
            let grid = term.grid();
            (grid.topmost_line().0..=grid.bottommost_line().0)
                .map(|line| row_text(grid, GridLine(line)).trim_end().to_owned())
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>()
        };
        hear(snapshot(&format!("{old}% half"), "running"));
        hear(json!({ "type": "cleared", "threadId": "t", "terminalId": "term-1" }));
        assert_eq!(lines(), ["% half"]);
        let answer = "\x1b[H\x1b[2J\x1b[J% half\x1b[K";
        hear(json!({
            "type": "output", "threadId": "t", "terminalId": "term-1", "data": answer
        }));
        assert_eq!(lines(), ["% half"]);
        hear(snapshot(answer, "running"));
        assert_eq!(lines(), ["% half"]);
    }

    /// A snapshot shows nothing of what an owed Clear is to clear. When it can be from before or
    /// after one, it does not show and a new attach is asked for.
    #[test]
    fn a_snapshot_shows_nothing_an_owed_clear_is_to_clear() {
        let (term, shared) = test_term();
        let mut processor = AnsiProcessor::new();
        let mut hear = |value| {
            let outcome = apply_remote_event(&term, &shared, &mut processor, event(value));
            let term = term.lock();
            let grid = term.grid();
            let lines = (grid.topmost_line().0..=grid.bottommost_line().0)
                .map(|line| row_text(grid, GridLine(line)).trim_end().to_owned())
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>();
            (lines, outcome.again)
        };
        let shows = |lines: &[&str]| (lines.iter().map(ToString::to_string).collect(), false);
        let keeps = |lines: &[&str]| (lines.iter().map(ToString::to_string).collect(), true);
        let cleared = || json!({ "type": "cleared", "threadId": "t", "terminalId": "term-1" });
        let old: String = (1..=40).map(|n| format!("old-{n}\r\n")).collect();
        let before = || snapshot(&format!("{old}% half"), "running");
        let after = || snapshot("new-1\r\nnew-2\r\n% ", "running");
        let new = ["new-1", "new-2", "%"];

        // What a program left open, and what it was started from, do not come later either.
        shared.owed().ask(kept("% half"));
        let held_back = snapshot(&format!("{old}\x1b[?2026hold-41\r\nold-42"), "running");
        assert_eq!(hear(held_back), shows(&[]));
        let output = |data: &str| json!({ "type": "output", "threadId": "t", "terminalId": "term-1", "data": data });
        assert_eq!(hear(output("% ")), shows(&["%"]));
        let behind = snapshot(&format!("{old}old-41\x1b[?1049h\x1b[Hvim"), "running");
        assert_eq!(hear(behind), shows(&["vim"]));
        assert_eq!(hear(output("\x1b[?1049l% ")), shows(&["%"]));
        // A last row that only starts like the one that showed holds more than that.
        let more = snapshot(&format!("{old}% half old-41"), "running");
        assert_eq!(hear(more), shows(&[]));
        assert_eq!(hear(output("\x1b[?2026hold-43\r\n")), shows(&[]));
        assert_eq!(hear(cleared()), shows(&[]), "held back until the Clear");
        *shared.owed() = OwedClears::default();

        // Two Clears, neither sent: the snapshot is from before both.
        shared.owed().ask(kept("% half"));
        shared.owed().ask(kept("% half"));
        shared.owed().attach();
        assert_eq!(hear(before()), shows(&["% half"]));
        // Its last row can be output this viewer never showed.
        let unfinished = snapshot(&format!("{old}old-41 is unfin"), "running");
        assert_eq!(hear(unfinished), shows(&[]));
        assert_eq!(hear(before()), shows(&["% half"]));
        shared.owed().send();
        assert_eq!(hear(cleared()), shows(&["% half"]));
        shared.owed().settle(true);
        assert_eq!(hear(before()), shows(&["% half"]), "one is still owed");
        // It is on its way: before or after, nobody can tell.
        shared.owed().send();
        assert_eq!(hear(before()), keeps(&["% half"]));
        // Its answer overtook the stream, or the stream dropped `cleared`.
        shared.owed().settle(true);
        assert_eq!(hear(before()), keeps(&["% half"]));
        assert_eq!(hear(after()), keeps(&["% half"]));
        shared.owed().attach();
        assert_eq!(hear(after()), shows(&new), "attached since");
        assert_eq!(hear(after()), shows(&new), "and again on the same stream");

        // In order: sent, told, answered.
        shared.owed().ask(KeptRow::default());
        shared.owed().send();
        assert_eq!(hear(cleared()), shows(&["%"]));
        shared.owed().settle(true);
        assert_eq!(hear(after()), shows(&new));
        // Its connection went: it is owed again.
        shared.owed().ask(kept("%"));
        shared.owed().send();
        shared.owed().settle(false);
        shared.owed().attach();
        assert_eq!(hear(before()), shows(&[]), "only `%` showed");
        shared.owed().ask(kept("% half"));
        assert_eq!(hear(before()), shows(&["% half"]));
    }

    /// What the next session of a terminal does about a Clear, at every point the last one can go.
    #[test]
    fn a_session_that_goes_leaves_what_is_left_of_its_clear() {
        let whole = || Some(Owed::Clear(kept("% half")));
        let redraw = || Some(Owed::Redraw(kept("% half")));
        let mut owed = OwedClears::default();
        assert_eq!(owed.rest(), None);
        owed.ask(kept("% half"));
        assert_eq!(owed.rest(), whole());
        owed.send();
        assert_eq!(owed.rest(), whole(), "it may not have arrived");
        owed.send();
        owed.heard();
        assert_eq!(owed.rest(), redraw(), "the stream told of it");
        owed.ask(kept("% half"));
        owed.send();
        owed.settle(true);
        assert_eq!(owed.rest(), redraw(), "the history is empty");

        let (term, shared) = test_term();
        *shared.owed() = owed;
        shared.owed().attach();
        let mut processor = AnsiProcessor::new();
        let mut hear = |history| {
            let event = event(snapshot(history, "running"));
            assert!(!apply_remote_event(&term, &shared, &mut processor, event).again);
            shared.owed().rest()
        };
        assert_eq!(hear("new-1\r\n"), redraw(), "no prompt yet");
        let programs = "new-1\r\n\x1b[H\x1b[2Jnew-2\r\n";
        assert_eq!(hear(programs), redraw(), "a program cleared the screen");
        assert_eq!(hear("new-1\r\n\x1b[H\x1b[2J% half"), None, "drawn");
    }

    #[test]
    fn a_replay_shows_the_prompt_only_where_it_is() {
        // The row Clear kept and where its cursor stood, a row of the replay with the cursor when
        // it is there, and whether that is the row again without and with a screen clear before it.
        let end = usize::MAX;
        for (row, cursor, replay, at, shown) in [
            ("$ echo half", end, "$ echo half", None, [true, true]),
            ("$ echo half", end, "$ echo halfway", None, [true, true]),
            ("$ echo hal", end, "$ echo half", None, [true, true]),
            ("$ echo half", end, "$ echo", None, [false, false]),
            ("$ echo half", end, "echo half", None, [false, false]),
            ("$ echo half", end, "echo half", Some(9), [false, false]),
            ("$ echo half", end, "run $ echo half", None, [false, false]),
            ("$ echo half", end, "f", Some(1), [false, false]),
            // The cursor stands in what is typed. The text behind it counts as well.
            ("$ echo half", 10, "$ echo half", Some(10), [true, true]),
            ("$ echo half", 10, "$ echo half", None, [true, true]),
            ("$ echo half", 2, "$ echo half", Some(2), [true, true]),
            ("$ echo half", 10, "$ echo hal", Some(10), [false, false]),
            ("$ echo half", 10, "$ echo halt", None, [false, false]),
            ("$ echo half", 10, "$ echo halxf", Some(11), [false, true]),
            ("$ echo half", 10, "$ echo halxf", None, [false, false]),
            // Output shared the row, and the shell drew its prompt without it.
            ("old$ echo half", end, "$ echo half", None, [false, true]),
            ("old$ echo half", 13, "$ echo half", Some(10), [false, true]),
            (
                "old$ echo half",
                13,
                "$ echo halt",
                Some(10),
                [false, false],
            ),
            ("old$ echo hal", end, "$ echo half", None, [false, true]),
            ("old$", end, "$", Some(1), [false, true]),
            ("old agent$ ", end, "agent$", Some(7), [false, true]),
            ("old agent$ ", end, "old", Some(3), [false, false]),
            ("old $ echo half", end, "$ echo half", None, [false, true]),
            (
                "old ❯ echo half",
                14,
                "❯ echo half",
                Some(10),
                [false, true],
            ),
            ("old $ echo half", end, "echo half", Some(9), [false, false]),
            ("old$", end, "$", None, [false, false]),
            // A bare prompt, and output that only starts alike.
            ("$ ", end, "$", None, [true, true]),
            ("$ ", end, "$HOME", None, [false, false]),
            ("$ ", end, "$HOME", Some(5), [false, false]),
            ("$", end, "$HOME", Some(5), [false, false]),
            ("$ ", end, "$ make", None, [false, false]),
            ("$ ", end, "$ make", Some(6), [false, true]),
            // A right prompt can come, and its clock goes on.
            ("$ ", end, "$      12:00", None, [false, true]),
            ("$      12:00", 2, "$      12:01", Some(2), [false, true]),
            (
                "$ half     12:00",
                6,
                "$ half     12:01",
                None,
                [false, true],
            ),
            (
                "$ half     12:00",
                5,
                "$ half     12:01",
                None,
                [false, true],
            ),
            (
                "$ half     12:00",
                5,
                "$ halt     12:01",
                None,
                [false, false],
            ),
            ("$ half     12:00", 6, "$ half", Some(6), [false, true]),
            ("$ half     12:00", 5, "$ half", None, [false, true]),
            ("é> ü", end, "é> ü", None, [true, true]),
            ("", end, "$", None, [false, false]),
            ("", end, "", None, [false, false]),
        ] {
            let cursor = cursor.min(row.chars().count());
            let kept = kept_at(row, cursor);
            let replay_row: Vec<char> = format!("{replay}   ").chars().collect();
            let found = [false, true].map(|cleared| kept.shows_in(&replay_row, at, cleared));
            assert_eq!(found, shown, "{row:?} at {cursor}, {replay:?} at {at:?}");
        }
    }

    /// A long command wraps at another column when the replay is drawn before the new size is
    /// known, and the cursor can stand in any of its rows.
    #[test]
    fn a_wrapped_command_is_found_at_any_width() {
        let command = format!("$ {}", "word ".repeat(60));
        for shared in ["", "old", &format!("old%{}\r \r", " ".repeat(76))] {
            for left in [0, 1, 100, 298] {
                let draw = |columns: u16, text: &str| {
                    let (term, _shared) = test_term();
                    let mut term = term.lock();
                    term.resize(GridSize {
                        cols: columns,
                        ..GridSize::default()
                    });
                    let mut processor: AnsiProcessor = AnsiProcessor::new();
                    processor.advance(&mut *term, text.as_bytes());
                    let cursor = term.grid().cursor.point;
                    let at = cursor.line.0 as usize * usize::from(columns) + cursor.column.0;
                    let to = at - left;
                    let (line, column) = (to / usize::from(columns), to % usize::from(columns));
                    let place = format!("\x1b[{};{}H", line + 1, column + 1);
                    processor.advance(&mut *term, place.as_bytes());
                    (KeptRow::of(&term), term.grid().clone())
                };
                let (kept, _) = draw(77, &format!("{shared}{command}"));
                for columns in [77, 80, 60] {
                    let case = format!("{shared:?}, {left} left, {columns} columns");
                    let (_, grid) = draw(columns, &format!("new-1\r\n{command}"));
                    assert!(shows_kept_row(&grid, &kept, true), "{case}");
                    let other = command.replacen("word", "work", 1);
                    let (_, grid) = draw(columns, &format!("new-1\r\n{other}"));
                    assert!(!shows_kept_row(&grid, &kept, true), "{case}, another");
                }
            }
        }
    }

    #[test]
    fn the_reattach_delay_grows_and_stops_at_five_seconds() {
        let delays: Vec<u64> = (0..8)
            .map(|failures| u64::try_from(reattach_delay(failures).as_millis()).unwrap_or(0))
            .collect();
        assert_eq!(delays, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
    }

    #[test]
    fn the_size_survives_the_round_trip_for_a_reattach() {
        let state = RemoteState::new(GridSize::default());
        let next = GridSize {
            cols: 132,
            rows: 43,
            ..GridSize::default()
        };
        state.set_size(next);
        assert_eq!(state.cols_rows(), (132, 43));
        // The size a server hears is that of the whole cells drawn, whatever is left over.
        for (width, height, cols_rows) in [
            (612.0, 254.0, (76, 14)),
            (639.9, 270.0, (79, 15)),
            (5.0, 5.0, (2, 1)),
        ] {
            state.set_size(GridSize::fitting(size(px(width), px(height)), 8.0, 18.0));
            assert_eq!(state.cols_rows(), cols_rows, "{width}x{height}");
        }
    }

    #[test]
    fn an_exited_or_failed_terminal_ends_the_session() {
        let (term, shared) = test_term();
        let mut processor = AnsiProcessor::new();
        let outcome = apply_remote_event(
            &term,
            &shared,
            &mut processor,
            event(snapshot("", "exited")),
        );
        assert_eq!(outcome.end, Some(RemoteEnd::Exited));
        let error = event(json!({
            "type": "error", "threadId": "t", "terminalId": "term-1", "message": "no such folder"
        }));
        let outcome = apply_remote_event(&term, &shared, &mut processor, error);
        assert_eq!(
            outcome.end,
            Some(RemoteEnd::Failed("no such folder".to_owned()))
        );
    }
}

/// Clear, then what the shell and the window do next. The shell is played: a real one answers the
/// form feed with the same bytes (`a_real_shell_keeps_cleared_output_away`).
#[cfg(test)]
mod clear_tests {
    use super::*;
    use gpui_kit::TestAppContext;

    struct Shell {
        panel: Entity<TerminalPanel>,
        processor: AnsiProcessor,
    }

    impl Shell {
        fn new(cx: &mut TestAppContext) -> Self {
            let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
            let tokens = Tokens::derive(&theme);
            let panel = cx.new(|cx| TerminalPanel::new(tokens, cx));
            cx.update(|cx| {
                panel.update(cx, |panel, cx| {
                    let key = panel.target.key.clone();
                    panel.insert_session_for_test(key, false, cx);
                });
            });
            Self {
                panel,
                processor: AnsiProcessor::new(),
            }
        }

        fn print(&mut self, cx: &mut TestAppContext, text: &str) {
            let (term, shared) = cx.read(|cx| {
                let session = self.panel.read(cx).session().expect("a session");
                (session.term.clone(), session.shared.clone())
            });
            let mut term = term.lock();
            let output = shared.answer().pass(text.as_bytes());
            self.processor.advance(&mut *term, &output);
            drop(term);
            Listener(shared).send_event(TermEvent::Wakeup);
            cx.run_until_parked();
        }

        /// Prints `count` numbered lines.
        fn print_lines(&mut self, cx: &mut TestAppContext, name: &str, count: usize) {
            let lines: String = (1..=count).map(|n| format!("{name}-{n}\r\n")).collect();
            self.print(cx, &lines);
        }

        /// zsh's answer to a form feed, with `prompt` as it stands.
        fn answer(&mut self, cx: &mut TestAppContext, prompt: &str) {
            let answer = format!("\x1b[H\x1b[2J\x1b[0m\x1b[27m\x1b[24m\x1b[J{prompt}\x1b[K");
            self.print(cx, &answer);
        }

        /// Keys the shell has not echoed yet.
        fn press(&self, cx: &mut TestAppContext, text: &str) {
            cx.update(|cx| self.panel.update(cx, |panel, cx| panel.send_text(text, cx)));
        }

        fn clear(&self, cx: &mut TestAppContext) {
            cx.update(|cx| self.panel.update(cx, |panel, cx| panel.clear_terminal(cx)));
        }

        fn resize(&self, cx: &mut TestAppContext, cols: u16, rows: u16) {
            let next = GridSize {
                cols,
                rows,
                ..GridSize::default()
            };
            cx.update(|cx| self.panel.update(cx, |panel, _| panel.resize(next)));
        }

        fn lines(&self, cx: &TestAppContext) -> Vec<String> {
            cx.read(|cx| self.panel.read(cx).lines_for_test())
        }

        /// Makes the window lower and higher, narrower and wider: only `expected` is ever there.
        fn assert_only(&self, cx: &mut TestAppContext, expected: &[&str], case: &str) {
            assert_eq!(self.lines(cx), expected, "{case}");
            for (cols, rows) in [(80, 8), (80, 24), (80, 50), (60, 24), (100, 24), (80, 24)] {
                self.resize(cx, cols, rows);
                assert_eq!(self.lines(cx), expected, "{case}, then {cols}x{rows}");
            }
        }
    }

    #[gpui_kit::test]
    fn cleared_output_never_returns_and_the_prompt_stays_once(cx: &mut TestAppContext) {
        // Less than the view, more than the view, and a last line without a line feed, after
        // which zsh fills the row up so that its prompt starts on the next one.
        let unfinished = format!("old%{}\r \r", " ".repeat(79));
        for (count, last) in [(5, ""), (100, ""), (5, unfinished.as_str())] {
            for prompt in ["% echo half", "~/code\r\n% echo half"] {
                let case = format!("{count} lines, {last:?}, {prompt:?}");
                let mut shell = Shell::new(cx);
                shell.print_lines(cx, "old", count);
                shell.print(cx, &format!("{last}{prompt}"));
                shell.clear(cx);
                // The shell has not answered yet. A window that changes now brings nothing back.
                shell.assert_only(cx, &["% echo half"], &format!("{case}, unanswered"));
                shell.answer(cx, prompt);
                let expected: Vec<&str> = prompt.split("\r\n").collect();
                shell.assert_only(cx, &expected, &case);
                // Typing goes on where it was.
                shell.print(cx, "way\r\n");
                shell.print_lines(cx, "new", 60);
                let lines = shell.lines(cx);
                assert_eq!(lines[expected.len() - 1], "% echo halfway", "{case}");
                assert_eq!(lines.len(), expected.len() + 60, "{case}: {lines:?}");
            }
        }
    }

    #[gpui_kit::test]
    fn an_answer_in_pieces_or_after_more_typing_leaves_one_prompt(cx: &mut TestAppContext) {
        let mut shell = Shell::new(cx);
        shell.print_lines(cx, "old", 30);
        shell.press(cx, "echo hal");
        shell.print(cx, "% echo hal");
        shell.press(cx, "f");
        shell.clear(cx);
        shell.print(cx, "f");
        shell.print(cx, "\x1b[H\x1b[2J");
        shell.print(cx, "\x1b[J% ec");
        shell.print(cx, "ho half");
        shell.assert_only(cx, &["% echo half"], "in pieces");

        // The text typed fills more than one row, with the cursor in the last.
        let typed = format!("% {}", "x".repeat(198));
        let mut shell = Shell::new(cx);
        shell.print_lines(cx, "old", 30);
        shell.print(cx, &typed);
        shell.clear(cx);
        shell.answer(cx, &typed);
        assert_eq!(shell.lines(cx).concat(), typed);
        shell.resize(cx, 80, 8);
        shell.resize(cx, 80, 24);
        assert_eq!(shell.lines(cx).concat(), typed);
    }

    /// Bash starts its prompt behind output that ends without a line feed, so both share a row.
    #[gpui_kit::test]
    fn output_on_the_prompts_row_goes_once_the_shell_answers(cx: &mut TestAppContext) {
        for (count, late) in [(0, ""), (5, ""), (100, ""), (5, "f")] {
            let case = format!("{count} lines, {late:?} typed late");
            let mut shell = Shell::new(cx);
            shell.print_lines(cx, "old", count);
            shell.press(cx, "echo hal");
            shell.print(cx, "old$ echo hal");
            shell.press(cx, late);
            shell.clear(cx);
            shell.assert_only(cx, &["old$ echo hal"], &format!("{case}, unanswered"));
            shell.print(cx, late);
            let prompt = format!("$ echo hal{late}");
            shell.print(cx, &format!("\x1b[H\x1b[2J{prompt}"));
            shell.assert_only(cx, &[&prompt], &case);
            shell.print(cx, "\r\n");
            shell.print_lines(cx, "new", 60);
            assert_eq!(shell.lines(cx).len(), 61, "{case}");
        }
    }

    /// A program that draws its status over again also clears the screen. The lines it completed
    /// since Clear stay, whatever the next one starts with.
    #[gpui_kit::test]
    fn a_programs_own_clear_keeps_the_lines_it_completed(cx: &mut TestAppContext) {
        let draws: [(&[&str], &[&str]); 4] = [
            (
                &[" done\r\n\x1b[H\x1b[2Jstep 10"],
                &["step 1 done", "step 10"],
            ),
            (
                &[" done\r\n", "\x1b[H\x1b[2J", "step 1 done"],
                &["step 1 done", "step 1 done"],
            ),
            (&["\r\n", "\x1b[2J\x1b[H", "step 1"], &["step 1", "step 1"]),
            // The terminal shows the form feed: a program is at work, no shell.
            (&["^L ok\x1b[H\x1b[2Jstep 1"], &["step 1^L ok", "step 1"]),
        ];
        for (output, expected) in draws {
            let mut shell = Shell::new(cx);
            shell.print_lines(cx, "old", 40);
            shell.print(cx, "step 1");
            shell.clear(cx);
            for part in output {
                shell.print(cx, part);
            }
            shell.assert_only(cx, expected, &format!("{output:?}"));
        }
    }

    /// A program that turned the echo off and draws with the cursor sends no line feed and shows no
    /// form feed. What it wrote since Clear stays, and its saved cursor is its own.
    #[gpui_kit::test]
    fn a_program_that_moves_the_cursor_keeps_its_output_and_its_saved_place(
        cx: &mut TestAppContext,
    ) {
        let draws: [(&str, &[&str], (i32, usize)); 9] = [
            (
                "\x1b[2;5H\x1b7done\x1b[H\x1b[2J\x1b8next",
                &["step 1", "    done", "    next"],
                (1, 4),
            ),
            (
                "\x1b[2;5Hdone\x1b7\x1b[H\x1b[2J\x1b8next",
                &["step 1", "    done", "        next"],
                (1, 8),
            ),
            (
                "\x1b[Bdone\x1b[H\x1b[2Jnext",
                &["step 1", "      done", "next"],
                (0, 0),
            ),
            // On the same row, behind the old text, over it, and in a colour.
            (
                " done\x1b[H\x1b[2Jstep 10",
                &["step 1 done", "step 10"],
                (0, 0),
            ),
            ("\rstep 2\x1b[H\x1b[2Jstep 3", &["step 2", "step 3"], (0, 0)),
            (
                "\x1b[10G\x1b[32mdone\x1b[m\x1b[H\x1b[2Jnext",
                &["step 1   done", "next"],
                (0, 0),
            ),
            ("\x1b[H\x1b[Knew\x1b[2J\x1b[Hnext", &["new", "next"], (0, 0)),
            // Nothing new was drawn. The place it saved before Clear still holds.
            ("\x1b[H\x1b[2J\x1b8next", &["      next"], (0, 6)),
            ("\x1b[2J\x1b8next", &["      next"], (0, 6)),
        ];
        for (output, expected, (row, col)) in draws {
            for cut in 0..=output.len() {
                let case = format!("{output:?} cut at {cut}");
                let mut shell = Shell::new(cx);
                shell.print_lines(cx, "old", 40);
                shell.print(cx, "step 1\x1b7");
                shell.clear(cx);
                shell.print(cx, &output[..cut]);
                shell.print(cx, &output[cut..]);
                let at = cx.read(|cx| {
                    let panel = shell.panel.read(cx);
                    let term = panel.session().expect("a session").term.lock();
                    term.grid()[GridLine(row)][Column(col)].c
                });
                let last = expected.last().expect("a line").trim_start();
                assert_eq!(Some(at), last.chars().next(), "{case}");
                if cut == 0 {
                    shell.assert_only(cx, expected, &case);
                } else {
                    assert_eq!(shell.lines(cx), expected, "{case}");
                }
            }
        }
    }

    #[test]
    fn the_answer_is_erased_in_place_wherever_the_output_is_cut() {
        for (output, before, erase) in [
            ("f\x1b[H\x1b[2", "f\x1b[H\x1b[2", ERASE_FROM_HOME),
            ("\x1b[?25l\x1b[1;1H\x1b[0m\x1b[2", "", ERASE_FROM_HOME),
            (
                "\x1b]133;A\x07\x1b[32mlf\x1b[m\x08 \x08\x1b[2",
                "",
                ERASE_AROUND,
            ),
        ] {
            let before = if before.is_empty() { output } else { before };
            let output = format!("{output}J$ half\x1b[2J");
            let expected = [before.as_bytes(), erase, b"$ half\x1b[2J"].concat();
            for cut in 0..=output.len() {
                let mut answer = ClearAnswer::default();
                answer.typed(b"\x1b[Ahalf");
                answer.await_it(true);
                let (head, tail) = output.as_bytes().split_at(cut);
                let mut passed = answer.pass(head).into_owned();
                passed.extend_from_slice(&answer.pass(tail));
                assert_eq!(passed, expected, "{output:?} cut at {cut}");
            }
            let mut idle = ClearAnswer::default();
            assert!(matches!(idle.pass(output.as_bytes()), Cow::Borrowed(_)));
        }
    }

    #[gpui_kit::test]
    fn clear_while_a_program_prints_keeps_what_comes_after(cx: &mut TestAppContext) {
        let mut shell = Shell::new(cx);
        shell.print(cx, "% make\r\n");
        shell.print_lines(cx, "old", 40);
        shell.print(cx, "step 1");
        shell.clear(cx);
        shell.print(cx, " done\r\n");
        shell.print_lines(cx, "new", 60);
        let mut expected = vec!["step 1 done".to_owned()];
        expected.extend((1..=60).map(|n| format!("new-{n}")));
        assert_eq!(shell.lines(cx), expected);
        // The program ends, and only now the shell reads the form feed.
        shell.print(cx, "% ");
        shell.answer(cx, "% ");
        let expected: Vec<&str> = expected
            .iter()
            .map(String::as_str)
            .chain(["%", "%"])
            .collect();
        assert_eq!(shell.lines(cx), expected);

        // Every new line can be scrolled back to.
        cx.update(|cx| {
            shell.panel.update(cx, |panel, _| {
                let mut term = panel.session().expect("a session").term.lock();
                term.scroll_display(Scroll::Top);
                let top = GridLine(-(term.grid().display_offset() as i32));
                let row: String = (0..11).map(|col| term.grid()[top][Column(col)].c).collect();
                assert_eq!(row, "step 1 done");
            });
        });
        shell.clear(cx);
        shell.answer(cx, "% ");
        shell.assert_only(cx, &["%"], "cleared again, from the top of the scrollback");
    }

    /// A prompt no shell redraws scrolls away with its command, like any line.
    #[gpui_kit::test]
    fn an_unanswered_prompt_stays_in_the_scrollback(cx: &mut TestAppContext) {
        let mut shell = Shell::new(cx);
        shell.print_lines(cx, "old", 40);
        shell.print(cx, "sql> ");
        shell.clear(cx);
        shell.print(cx, "select\r\n");
        for n in 1..=30 {
            shell.print(cx, &format!("row-{n}\r\n"));
        }
        shell.print(cx, "sql> ");
        let lines = shell.lines(cx);
        assert_eq!(lines.first().map(String::as_str), Some("sql> select"));
        assert_eq!(lines.len(), 32, "{lines:?}");
    }

    #[gpui_kit::test]
    fn clear_reaches_the_lines_behind_a_full_screen_program(cx: &mut TestAppContext) {
        let mut shell = Shell::new(cx);
        shell.print_lines(cx, "old", 40);
        shell.print(cx, "% vim\r\n\x1b[?1049h\x1b[H\x1b[31mtext in vim");
        shell.clear(cx);
        assert_eq!(
            shell.lines(cx),
            ["text in vim"],
            "the program's screen stays"
        );
        shell.print(cx, "\x1b[?1049l\x1b[0m% ");
        shell.assert_only(cx, &["%"], "after the program");
    }

    /// The same with the user's own zsh, which needs a real PTY and its time.
    #[gpui_kit::test]
    #[ignore = "starts a real zsh"]
    fn a_real_shell_keeps_cleared_output_away(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let shell = Shell::new(cx);
        let wait = |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&[String]) -> bool| {
            for _ in 0..200 {
                cx.run_until_parked();
                if done(&shell.lines(cx)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            panic!("no {what}: {:?}", shell.lines(cx));
        };
        let send = |cx: &mut TestAppContext, text: &str| {
            cx.update(|cx| {
                shell
                    .panel
                    .update(cx, |panel, cx| panel.send_text(text, cx))
            });
        };
        cx.update(|cx| {
            shell.panel.update(cx, |panel, _| {
                spawn_pty(panel.session_mut().expect("a session"), "/".into())
                    .expect("the shell starts");
            });
        });
        send(cx, "PS1='ready> '; PROMPT=$PS1; seq -f 'old-%g' 100\n");
        wait(cx, "output", &|lines| {
            lines.iter().any(|l| l == "old-100") && lines.last().is_some_and(|l| l == "ready>")
        });
        send(cx, "echo half");
        wait(cx, "typing", &|lines| {
            lines.last().is_some_and(|l| l == "ready> echo half")
        });
        shell.clear(cx);
        std::thread::sleep(Duration::from_millis(500));
        cx.run_until_parked();
        for rows in [24, 8, 40, 24] {
            shell.resize(cx, 80, rows);
            std::thread::sleep(Duration::from_millis(300));
            cx.run_until_parked();
            assert_eq!(shell.lines(cx), ["ready> echo half"], "{rows} rows");
        }

        // The same in bash, whose prompt starts on the row of unfinished output.
        send(cx, "\u{15}exec bash --norc --noprofile\n");
        std::thread::sleep(Duration::from_millis(500));
        send(cx, "PS1='bash> '; seq -f 'old-%g' 100; printf old\n");
        wait(cx, "bash's prompt", &|lines| {
            lines.last().is_some_and(|l| l == "oldbash>")
        });
        send(cx, "echo half");
        wait(cx, "typing in bash", &|lines| {
            lines.last().is_some_and(|l| l == "oldbash> echo half")
        });
        shell.clear(cx);
        for rows in [24, 8, 40, 24] {
            std::thread::sleep(Duration::from_millis(300));
            shell.resize(cx, 80, rows);
            std::thread::sleep(Duration::from_millis(300));
            cx.run_until_parked();
            assert_eq!(shell.lines(cx), ["bash> echo half"], "bash, {rows} rows");
        }
    }
}
