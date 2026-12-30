//! One Remote Control session of the window's pool, and what ends, parks and resumes it.
//!
//! The panel keeps one [`RemoteControlSession`] per target it opened, whichever thread did. An
//! entry outlives its socket, so the reason it ended stays:
//!
//! - **shown**: `stream` runs, `park_timer` is `None`;
//! - **parked**: `stream` runs without video, until `park_timer` or an eviction closes it;
//! - **closed**: no `stream`, `Connecting`. Showing the target connects again;
//! - **ended**: no `stream`, `Disconnected`. Only the user connects to it again.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Instant;

use conn_client::screen::{MouseButton as ScreenButton, ScreenClientMessage};
use gpui_kit::Task;

use super::vm_paste::PasteQueue;
use super::vm_stream::{
    HeldKeys, ScreenTarget, VmConfig, VmFrame, VmHello, VmStatus, VmStreamHandle, diagnostic,
    ends_with_presence, is_resize,
};
use super::vm_stream_stats::VmStreamStats;

/// Why a Mac's desktop does not fill the panel.
pub(super) const CANNOT_RESIZE: &str =
    "Remote Control on this Mac cannot resize its display, so it is fitted instead.";

/// How many targets stay parked besides the shown one. One more closes the least recently used.
pub(super) const MAX_PARKED_REMOTE_SESSIONS: usize = 6;

/// [`ScreenTarget::key`]: an instance id, or `node:<name>`.
pub(super) type TargetKey = String;

/// What an async callback was started for. Generations come from one counter of the panel and
/// never repeat, so a callback of an older session, or an older park, matches nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionId {
    pub(super) key: TargetKey,
    pub(super) generation: u64,
}

/// The end of a park. Dropping it cancels the timer.
pub(super) struct ParkTimer {
    /// When the park began, on the panel's counter: the lowest is the least recently used.
    pub(super) generation: u64,
    pub(super) expiry: Task<()>,
}

/// The tasks that read a session's frames and events.
#[derive(Default)]
pub(super) struct StreamTasks {
    pub(super) _tasks: Vec<Task<()>>,
    /// Records its drop, which [`RemoteControlSession::close`] orders before the stop.
    #[cfg(test)]
    pub(super) _probe: Option<DropProbe>,
}

/// Runs its closure when dropped.
#[cfg(test)]
pub(super) struct DropProbe(pub(super) Box<dyn Fn()>);

#[cfg(test)]
impl Drop for DropProbe {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// A target's session and everything that belongs to it alone.
pub(super) struct RemoteControlSession {
    pub(super) target: ScreenTarget,
    pub(super) stream: Option<VmStreamHandle>,
    pub(super) stream_tasks: StreamTasks,
    /// The [`SessionId::generation`] of the newest connection.
    pub(super) stream_gen: u64,
    /// Set while the session is parked.
    pub(super) park_timer: Option<ParkTimer>,
    pub(super) status: VmStatus,
    /// The Mac is away for now and its Screen still on: nothing connects until it is ready again.
    pub(super) away: bool,
    /// The newest decoded frame: the decoder's own pixel buffer, painted as it is.
    pub(super) frame: Option<VmFrame>,
    pub(super) stats: Rc<RefCell<VmStreamStats>>,
    /// The epoch of the `config` of the frame last painted for this session since its last
    /// resume. Input waits until it is the current `config`'s, so it never lands on a layout
    /// the user does not see yet, nor on a desktop that changed while it was parked.
    pub(super) frame_epoch: Option<u64>,
    /// The `(epoch, generation)` the viewport last painted; paint hands a new one to the panel.
    pub(super) painted: Rc<Cell<Option<(u64, u64)>>>,
    pub(super) config: Option<VmConfig>,
    pub(super) hello: Option<VmHello>,
    /// Why the display did not take the size last asked for, until it takes one.
    pub(super) resize_error: Option<String>,
    /// Whether this socket said `hello`, and so may be asked for a size (again after a reconnect).
    pub(super) configured: bool,
    /// The display size last asked of this socket, in points.
    pub(super) requested_size: Option<(u32, u32)>,
    /// The session just resumed: the first viewport size after it goes out without the debounce.
    pub(super) size_due: bool,
    /// Bumped by each viewport resize; a debounced resize only sends if it is still the newest.
    pub(super) resize_nonce: u64,
    pub(super) note: Option<String>,
    pub(super) held_keys: HeldKeys,
    pub(super) held_buttons: Vec<ScreenButton>,
    clipboard_nonce: u64,
    /// Pastes of both input paths, in step with this socket's clipboard writes.
    pub(super) pastes: PasteQueue,
    pub(super) copy_delay: Option<Task<()>>,
    /// The Copy waiting for the VM's clipboard. A reply to any other read is dropped.
    pub(super) copy_pending: Option<u64>,
    /// The clipboard reads this socket has not answered, oldest first. The VM answers them in
    /// order and a pause drops none, so a cancelled read keeps its place for its late reply.
    copy_reads: VecDeque<u64>,
    /// Text macOS is still composing (a dead key's accent, an input method's draft). It is
    /// sent only once composed.
    pub(super) marked: String,
}

impl Drop for RemoteControlSession {
    fn drop(&mut self) {
        self.close();
    }
}

impl RemoteControlSession {
    /// A target nothing connected to yet.
    pub(super) fn new(target: ScreenTarget) -> Self {
        Self {
            target,
            stream: None,
            stream_tasks: StreamTasks::default(),
            stream_gen: 0,
            park_timer: None,
            status: VmStatus::Connecting(None),
            away: false,
            frame: None,
            stats: Rc::new(RefCell::new(VmStreamStats::new(Instant::now(), "none"))),
            frame_epoch: None,
            painted: Rc::new(Cell::new(None)),
            config: None,
            hello: None,
            resize_error: None,
            configured: false,
            requested_size: None,
            size_due: false,
            resize_nonce: 0,
            note: None,
            held_keys: HeldKeys::default(),
            held_buttons: Vec::new(),
            clipboard_nonce: 0,
            pastes: PasteQueue::default(),
            copy_delay: None,
            copy_pending: None,
            copy_reads: VecDeque::new(),
            marked: String::new(),
        }
    }

    /// What this connection's callbacks are gated by.
    pub(super) fn id(&self) -> SessionId {
        SessionId {
            key: self.target.key(),
            generation: self.stream_gen,
        }
    }

    /// Whether the session is connected (input may still wait for an epoch).
    pub(super) const fn connected(&self) -> bool {
        matches!(self.status, VmStatus::Connected | VmStatus::TccRequired(_))
    }

    /// Whether it ended for good: only the user connects to it again.
    pub(super) const fn ended(&self) -> bool {
        matches!(self.status, VmStatus::Disconnected(_))
    }

    /// Whether the Mac's display should change to the viewport's `size`.
    pub(super) fn follows_viewport(&self, size: (u32, u32)) -> bool {
        self.configured && is_resize(self.requested_size, size)
    }

    /// Whether the note says why the picture is fitted.
    pub(super) fn notes_fit(&self) -> bool {
        self.note
            .as_deref()
            .is_some_and(|note| note == CANNOT_RESIZE || self.resize_error.as_deref() == Some(note))
    }

    pub(super) fn send(&self, message: ScreenClientMessage) -> bool {
        self.stream.as_ref().is_some_and(|s| s.send(message))
    }

    /// Sends a release (`release_all`, a key up, a button up). One that cannot be sent may
    /// leave input held on the VM, so the socket is dropped and the server releases it all.
    pub(super) fn send_release(&self, message: ScreenClientMessage) {
        if !self.send(message)
            && let Some(stream) = self.stream.as_ref()
        {
            stream.fail_socket();
        }
    }

    /// Input waits for the next painted frame again.
    pub(super) fn forget_shown(&mut self) {
        self.frame_epoch = None;
        self.painted.set(None);
    }

    /// Forget local input when focus or the socket goes away. Dropping the timer also
    /// prevents a queued copy from asking for the clipboard later.
    pub(super) fn reset_input(&mut self) {
        self.held_keys.clear();
        self.held_buttons.clear();
        self.marked.clear();
        self.pastes.cancel_all();
        self.copy_delay = None;
        self.copy_pending = None;
    }

    /// A clipboard read went out for a new Copy, which replaces the one waiting.
    pub(super) fn copy_sent(&mut self) -> u64 {
        self.clipboard_nonce = self.clipboard_nonce.wrapping_add(1);
        self.copy_reads.push_back(self.clipboard_nonce);
        self.copy_pending = Some(self.clipboard_nonce);
        self.clipboard_nonce
    }

    /// The oldest read was answered. Whether the Copy still waits for it.
    pub(super) fn copy_answered(&mut self) -> bool {
        self.copy_reads
            .pop_front()
            .is_some_and(|read| self.copy_pending.take_if(|copy| *copy == read).is_some())
    }

    /// The server turned the newest read away: no reply comes for it.
    pub(super) fn copy_refused(&mut self) {
        if let Some(read) = self.copy_reads.pop_back() {
            self.copy_pending.take_if(|copy| *copy == read);
        }
    }

    /// The socket is gone: the next one starts with nothing held or asked for, and numbers its
    /// epochs afresh. Its picture goes too: it is not of the desktop the next socket shows.
    pub(super) fn forget_socket(&mut self) {
        self.reset_input();
        self.pastes.reset();
        self.copy_reads.clear();
        self.note = None;
        self.configured = false;
        self.requested_size = None;
        self.resize_error = None;
        self.size_due = false;
        self.config = None;
        self.frame = None;
        self.forget_shown();
    }

    /// Closes the connection (sending `release_all` first). Showing the target connects again,
    /// unless it [`ended`](Self::ended).
    pub(super) fn close(&mut self) {
        self.park_timer = None;
        // The tasks go first, on this thread, so the end of the session never wakes a GPUI task
        // from a tokio thread.
        self.stream_tasks = StreamTasks::default();
        if let Some(mut stream) = self.stream.take() {
            stream.stop();
        }
        self.forget_socket();
        self.hello = None;
        if !self.ended() {
            self.status = VmStatus::Connecting(None);
        }
    }

    /// The Mac went to sleep, restarts or lost its network, and `why` says so. A session that ended only because of that
    /// comes back with it. One the user, another viewer or a lost grant ended stays ended.
    pub(super) fn go_away(&mut self, why: &str) {
        if matches!(&self.status, VmStatus::Disconnected(detail) if ends_with_presence(detail)) {
            self.status = VmStatus::Connecting(None);
        }
        self.close();
        self.away = true;
        if !self.ended() {
            self.status = VmStatus::Connecting(Some(why.to_owned()));
        }
    }

    /// The Mac's Screen is ready again. Showing the target connects with a grant of its own.
    pub(super) fn come_back(&mut self) {
        if std::mem::take(&mut self.away) && !self.ended() {
            self.status = VmStatus::Connecting(None);
        }
    }

    /// Closes the connection for good and says why.
    pub(super) fn end(&mut self, detail: String) {
        self.close();
        self.status = VmStatus::Disconnected(detail);
    }

    /// Parks a connected session: nothing stays held or pending on the hidden screen, and
    /// `release_all` goes before `pause`, which only a helper that reports it gets. False when
    /// there is no connected session to park.
    pub(super) fn park(&mut self) -> bool {
        let Some(hello) = self.hello.filter(|_| self.connected()) else {
            return false;
        };
        let Some(stream) = self.stream.as_ref() else {
            return false;
        };
        // First, so a socket the release drops ends instead of reconnecting.
        stream.park();
        diagnostic(format_args!(
            "event=parked target={} pause={}",
            stream.log_label(),
            hello.pause
        ));
        self.reset_input();
        // A resize still waiting out its debounce is not this viewport's any more.
        self.resize_nonce = self.resize_nonce.wrapping_add(1);
        self.send_release(ScreenClientMessage::ReleaseAll);
        if hello.pause {
            self.send(ScreenClientMessage::Pause);
        }
        // Input waits for a frame relayed after the resume to be painted.
        self.forget_shown();
        true
    }

    /// Resumes a parked session: `resume` to a helper that reports it, else a keyframe request,
    /// so the decoder starts again from a fresh picture. A helper without Screen Recording
    /// sends no video, so nothing asks it for a keyframe. Does nothing when it is not parked.
    pub(super) fn resume(&mut self) {
        if self.park_timer.take().is_none() {
            return;
        }
        let Some(stream) = self.stream.as_ref() else {
            return;
        };
        stream.resume();
        let pause = self.hello.is_some_and(|hello| hello.pause);
        let capture = self.hello.is_some_and(|hello| hello.tcc.screen_capture);
        diagnostic(format_args!(
            "event=resumed target={} pause={pause}",
            stream.log_label()
        ));
        if pause {
            self.send(ScreenClientMessage::Resume);
        } else if capture {
            self.send(ScreenClientMessage::RequestKeyframe);
        }
        self.forget_shown();
        self.size_due = true;
    }
}
