//! The client side of the persistent CEF host: [`HostProxy`] and [`PageHandle`].
//!
//! - [`HostProxy::connect`] authenticates the host over [`ipc::connect`] and runs the exact-match
//!   `HELLO` handshake.
//! - A receive thread applies what the host pushes: it caches each page's newest
//!   [`PageSnapshot`], role and controller epoch, so [`PageHandle::snapshot`],
//!   [`PageHandle::role`] and [`PageHandle::epoch`] never ask the host. It routes replies to the
//!   request waiting for them, and queues everything else for [`HostProxy::next_event`].
//!   Snapshots are cached, not queued.
//! - [`PageHandle::read_frame`] copies the newest frame from the page's shared-memory ring into a
//!   buffer the handle reuses, and moves to a new ring when the host announces one (a resize).
//! - Dropping a [`PageHandle`] sends `Detach` and nothing else. A live page is destroyed only by
//!   an explicit [`PageHandle::close`] or [`PageHandle::evict`].
//! - **DevTools.** [`PageHandle::open_devtools`] (or choosing Inspect in a right-click menu,
//!   [`PageHandle::reply_menu`]) makes the host announce the page's DevTools companion with
//!   `DevToolsAttached` *before* its frame ring, so the receive thread caches the companion as a
//!   page this client controls (with the parent's epoch) and keeps its ring.
//!   [`HostProxy::devtools_handle`] and [`PageHandle::devtools`] then give a usable handle on it.

use crate::ipc::{
    self, Connection, FrameRingReader, IpcError, PeerRequirement, ReadOutcome, RingGeometry,
};
use conn_web_proto::{
    CdpOutcome, CdpRequest, ClientToHost, CloseReason, ContextMenuReply, ControllerEpoch, DialogId,
    DialogReply, DocumentId, ExecuteJs, FrameRingAnnouncement, Hello, HostToClient, InputEnvelope,
    InputEvent, InputSeq, JsOutcome, MenuId, OpaqueBlob, PageId, PagePolicy, PageSnapshot,
    PickerId, PickerReply, Preamble, ProfileSelector, RejectReason, RequestId, Role, ScriptWorld,
    ShutdownReason,
};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use thiserror::Error;

/// How long a request waits for its reply by default.
pub const DEFAULT_REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// A failed proxy call.
#[derive(Debug, Error)]
pub enum ProxyError {
    /// The transport failed.
    #[error(transparent)]
    Ipc(#[from] IpcError),
    /// The host refused the command.
    #[error("host rejected the command: {0:?}")]
    Rejected(RejectReason),
    /// The connection to the host is gone.
    #[error("host connection closed")]
    Disconnected,
    /// The host sent `SHUTDOWN`.
    #[error("host shut down: {0:?}")]
    HostShutdown(ShutdownReason),
    /// No reply or event arrived in time.
    #[error("timed out waiting for the host")]
    Timeout,
    /// The command needs control of the page and this client does not hold it.
    #[error("this client does not control the page")]
    NotController,
    /// The host answered with an unexpected message.
    #[error("unexpected reply from the host")]
    UnexpectedReply,
}

/// What [`HostProxy::create_page`] creates.
#[derive(Clone, Debug)]
pub struct PageRequest {
    /// The first URL to load.
    pub url: String,
    /// The page's profile.
    pub profile: ProfileSelector,
    /// The page's policy.
    pub policy: PagePolicy,
    /// Frame width in device pixels.
    pub width: u32,
    /// Frame height in device pixels.
    pub height: u32,
    /// Device scale factor times 1000.
    pub scale_milli: u32,
}

#[derive(Default)]
struct PageState {
    snapshot: Option<Arc<PageSnapshot>>,
    role: Option<Role>,
    epoch: Option<ControllerEpoch>,
    pending_ring: Option<(FrameRingAnnouncement, OwnedFd)>,
    scale_milli: u32,
    closed: Option<CloseReason>,
    /// Live [`PageHandle`]s for the page; the last one to drop detaches.
    handles: usize,
    /// For a DevTools companion: the page it inspects.
    parent: Option<PageId>,
}

#[derive(Default)]
struct State {
    waiters: HashMap<RequestId, Sender<HostToClient>>,
    pages: HashMap<PageId, PageState>,
    closed: Option<ProxyClosed>,
}

#[derive(Clone, Copy, Debug)]
enum ProxyClosed {
    Disconnected,
    Shutdown(ShutdownReason),
}

impl ProxyClosed {
    fn error(self) -> ProxyError {
        match self {
            Self::Disconnected => ProxyError::Disconnected,
            Self::Shutdown(reason) => ProxyError::HostShutdown(reason),
        }
    }
}

struct Inner {
    sender: Mutex<Connection>,
    state: Arc<Mutex<State>>,
    events: Mutex<Receiver<HostToClient>>,
    next_request: AtomicU64,
    timeout: Duration,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Ends the receive thread; the host detaches whatever this client still held.
        lock(&self.sender).shutdown();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn send(&self, message: &ClientToHost) -> Result<(), ProxyError> {
        if let Some(closed) = lock(&self.state).closed {
            return Err(closed.error());
        }
        lock(&self.sender).send_message(message, None)?;
        Ok(())
    }

    fn request_id(&self) -> RequestId {
        RequestId(self.next_request.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends `message` and waits for the reply that carries `request`.
    fn call(&self, request: RequestId, message: &ClientToHost) -> Result<HostToClient, ProxyError> {
        let (tx, rx) = mpsc::channel();
        {
            let mut state = lock(&self.state);
            if let Some(closed) = state.closed {
                return Err(closed.error());
            }
            state.waiters.insert(request, tx);
        }
        if let Err(err) = lock(&self.sender).send_message(message, None) {
            lock(&self.state).waiters.remove(&request);
            return Err(err.into());
        }
        match rx.recv_timeout(self.timeout) {
            Ok(HostToClient::Rejected { reason, .. }) => Err(ProxyError::Rejected(reason)),
            Ok(reply) => Ok(reply),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.state).waiters.remove(&request);
                Err(ProxyError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(lock(&self.state)
                .closed
                .unwrap_or(ProxyClosed::Disconnected)
                .error()),
        }
    }
}

/// A connection to the persistent CEF host.
pub struct HostProxy {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for HostProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostProxy").finish_non_exhaustive()
    }
}

impl HostProxy {
    /// Connects to the host socket in `dir`, authenticates the host against `requirement`, and
    /// requires its `HELLO` to match `hello` exactly.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Ipc`] when the socket, authentication or handshake fails (a mismatched
    /// `HELLO` is [`IpcError::Handshake`] or [`IpcError::PeerShutdown`]).
    pub fn connect(
        dir: &Path,
        requirement: &PeerRequirement,
        hello: &Hello,
    ) -> Result<Self, ProxyError> {
        let mut conn = ipc::connect(dir, requirement)?;
        conn.set_read_timeout(Some(DEFAULT_REPLY_TIMEOUT))?;
        conn.handshake(hello)?;
        conn.set_read_timeout(None)?;
        Self::from_connection(conn)
    }

    /// Wraps a connection that already completed its handshake.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Ipc`] when the connection cannot be duplicated for the receive thread.
    pub fn from_connection(conn: Connection) -> Result<Self, ProxyError> {
        let receiver = conn.try_clone()?;
        let state = Arc::new(Mutex::new(State::default()));
        let (events_tx, events_rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name("conn-web-host-proxy".into())
            .spawn(move || receive_loop(receiver, &thread_state, &events_tx))
            .map_err(IpcError::Io)?;
        Ok(Self {
            inner: Arc::new(Inner {
                sender: Mutex::new(conn),
                state,
                events: Mutex::new(events_rx),
                next_request: AtomicU64::new(1),
                timeout: DEFAULT_REPLY_TIMEOUT,
            }),
        })
    }

    /// Creates a page; this client becomes its controller.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses, or a transport error.
    pub fn create_page(&self, page: PageRequest) -> Result<PageHandle, ProxyError> {
        let request = self.inner.request_id();
        let reply = self.inner.call(
            request,
            &ClientToHost::CreatePage {
                request,
                url: page.url,
                profile: page.profile,
                policy: page.policy,
                width: page.width,
                height: page.height,
                scale_milli: page.scale_milli,
            },
        )?;
        self.handle_from(reply)
    }

    /// Attaches to an existing page in `role`. Asking for control revokes the current controller.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] (`UnknownPage`) for a page the host does not hold, or a
    /// transport error.
    pub fn attach(&self, page: PageId, role: Role) -> Result<PageHandle, ProxyError> {
        let request = self.inner.request_id();
        let reply = self.inner.call(
            request,
            &ClientToHost::Attach {
                request,
                page,
                role,
            },
        )?;
        self.handle_from(reply)
    }

    fn handle_from(&self, reply: HostToClient) -> Result<PageHandle, ProxyError> {
        let HostToClient::Attached { snapshot, .. } = reply else {
            return Err(ProxyError::UnexpectedReply);
        };
        lock(&self.inner.state)
            .pages
            .entry(snapshot.page)
            .or_default()
            .handles += 1;
        Ok(PageHandle {
            inner: Arc::clone(&self.inner),
            page: snapshot.page,
            reader: None,
            buf: Vec::new(),
            next_seq: 1,
            detached: false,
        })
    }

    /// A handle on the DevTools companion `page`, once the host announced it
    /// (`DevToolsAttached`). It drives the companion with its parent's controller epoch.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] (`UnknownPage`) when this client holds no such companion.
    pub fn devtools_handle(&self, page: PageId) -> Result<PageHandle, ProxyError> {
        {
            let mut state = lock(&self.inner.state);
            let companion = state
                .pages
                .get_mut(&page)
                .filter(|p| p.parent.is_some() && p.closed.is_none())
                .ok_or(ProxyError::Rejected(RejectReason::UnknownPage))?;
            companion.handles += 1;
        }
        Ok(PageHandle {
            inner: Arc::clone(&self.inner),
            page,
            reader: None,
            buf: Vec::new(),
            next_seq: 1,
            detached: false,
        })
    }

    /// Asks the host to close every page and exit.
    ///
    /// # Errors
    ///
    /// A transport error.
    pub fn shutdown_host(&self) -> Result<(), ProxyError> {
        let request = self.inner.request_id();
        self.inner.send(&ClientToHost::ShutdownHost { request })
    }

    /// Sends any control message as is. Commands built here carry whatever epoch they name, so
    /// this is how a test forges a stale or foreign one.
    ///
    /// # Errors
    ///
    /// A transport error.
    pub fn send(&self, message: &ClientToHost) -> Result<(), ProxyError> {
        self.inner.send(message)
    }

    /// The next pushed message that is neither a snapshot nor a reply.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Timeout`] when none arrives in time, or the reason the connection closed.
    pub fn next_event(&self, timeout: Duration) -> Result<HostToClient, ProxyError> {
        let events = lock(&self.inner.events);
        match events.recv_timeout(timeout) {
            Ok(event) => Ok(event),
            Err(RecvTimeoutError::Timeout) => Err(ProxyError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(lock(&self.inner.state)
                .closed
                .unwrap_or(ProxyClosed::Disconnected)
                .error()),
        }
    }

    /// Why the connection closed, once it has.
    #[must_use]
    pub fn closed(&self) -> Option<ProxyError> {
        lock(&self.inner.state).closed.map(ProxyClosed::error)
    }
}

fn receive_loop(mut conn: Connection, state: &Mutex<State>, events: &Sender<HostToClient>) {
    let closed = loop {
        let received = match conn.recv() {
            Ok(received) => received,
            Err(_) => break ProxyClosed::Disconnected,
        };
        let message = match conn_web_proto::decode::<HostToClient>(&received.payload) {
            Ok(message) => message,
            Err(_) => match conn_web_proto::decode::<Preamble>(&received.payload) {
                Ok(Preamble::Shutdown { reason }) => break ProxyClosed::Shutdown(reason),
                // Anything else is a protocol violation: stop trusting the stream.
                _ => break ProxyClosed::Disconnected,
            },
        };
        if let Some(event) = apply(state, message, received.fd)
            && events.send(event).is_err()
        {
            break ProxyClosed::Disconnected;
        }
    };
    let mut state = lock(state);
    state.closed = Some(closed);
    // Dropping the waiters wakes every pending request with the close reason.
    state.waiters.clear();
}

/// Applies one pushed message to the cache and returns it when it is an event for the caller.
fn apply(state: &Mutex<State>, message: HostToClient, fd: Option<OwnedFd>) -> Option<HostToClient> {
    let mut state = lock(state);
    match message {
        HostToClient::Attached {
            request,
            role,
            epoch,
            snapshot,
        } => {
            let page = state.pages.entry(snapshot.page).or_default();
            page.role = Some(role);
            page.epoch = epoch;
            page.closed = None;
            page.scale_milli = snapshot.frame.map_or(page.scale_milli, |f| f.scale_milli);
            page.snapshot = Some(Arc::new(snapshot.clone()));
            let reply = HostToClient::Attached {
                request,
                role,
                epoch,
                snapshot,
            };
            reply_to(&mut state, request, reply)
        }
        // Pages this client holds no handle for (any more) are not cached.
        HostToClient::Snapshot(snapshot) => {
            if let Some(page) = state.pages.get_mut(&snapshot.page)
                && page
                    .snapshot
                    .as_ref()
                    .is_none_or(|old| snapshot.revision > old.revision)
            {
                page.snapshot = Some(Arc::new(snapshot));
            }
            None
        }
        HostToClient::FrameRing(announcement) => {
            if let (Some(page), Some(fd)) = (state.pages.get_mut(&announcement.page), fd) {
                page.scale_milli = announcement.geometry.scale_milli;
                page.pending_ring = Some((announcement, fd));
            }
            Some(HostToClient::FrameRing(announcement))
        }
        // Before its frame ring: the companion is a page this client controls from now on.
        HostToClient::DevToolsAttached {
            parent,
            epoch,
            snapshot,
        } => {
            let page = state.pages.entry(snapshot.page).or_default();
            page.role = Some(Role::Controller);
            page.epoch = Some(epoch);
            page.closed = None;
            page.parent = Some(parent);
            page.scale_milli = snapshot.frame.map_or(page.scale_milli, |f| f.scale_milli);
            page.snapshot = Some(Arc::new(snapshot.clone()));
            Some(HostToClient::DevToolsAttached {
                parent,
                epoch,
                snapshot,
            })
        }
        HostToClient::ControlRevoked { page, epoch } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.role = Some(Role::Observer);
                state_page.epoch = None;
            }
            Some(HostToClient::ControlRevoked { page, epoch })
        }
        HostToClient::PageClosed { page, reason } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.closed = Some(reason);
                state_page.role = None;
                state_page.epoch = None;
                state_page.pending_ring = None;
            }
            Some(HostToClient::PageClosed { page, reason })
        }
        HostToClient::JsResult { request, outcome } => reply_to(
            &mut state,
            request,
            HostToClient::JsResult { request, outcome },
        ),
        HostToClient::CdpResult {
            request,
            page,
            outcome,
        } => reply_to(
            &mut state,
            request,
            HostToClient::CdpResult {
                request,
                page,
                outcome,
            },
        ),
        HostToClient::Rejected {
            request: Some(request),
            page,
            reason,
        } => reply_to(
            &mut state,
            request,
            HostToClient::Rejected {
                request: Some(request),
                page,
                reason,
            },
        ),
        other => Some(other),
    }
}

/// Hands `reply` to the request waiting for it, or returns it as an event when none waits.
fn reply_to(state: &mut State, request: RequestId, reply: HostToClient) -> Option<HostToClient> {
    match state.waiters.remove(&request) {
        Some(waiter) => waiter.send(reply).err().map(|err| err.0),
        None => Some(reply),
    }
}

/// One frame copied out of a page's ring.
#[derive(Debug)]
pub struct Frame<'a> {
    /// The frame's number within its ring.
    pub frame_no: u64,
    /// The ring's geometry.
    pub geometry: RingGeometry,
    /// Device scale factor times 1000.
    pub scale_milli: u32,
    /// BGRA rows of `geometry.stride` bytes.
    pub bgra: &'a [u8],
}

/// A client's attachment to one page. Dropping the last handle for a page sends `Detach`, never
/// a close. Attaching again (for example to take control) gives another handle on the same
/// attachment; the role and epoch are the connection's, shared by every handle.
pub struct PageHandle {
    inner: Arc<Inner>,
    page: PageId,
    reader: Option<FrameRingReader>,
    buf: Vec<u8>,
    next_seq: u64,
    detached: bool,
}

impl std::fmt::Debug for PageHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageHandle")
            .field("page", &self.page)
            .finish_non_exhaustive()
    }
}

impl PageHandle {
    /// The page.
    #[must_use]
    pub fn id(&self) -> PageId {
        self.page
    }

    fn with_state<T>(&self, read: impl FnOnce(Option<&PageState>) -> T) -> T {
        read(lock(&self.inner.state).pages.get(&self.page))
    }

    /// The newest snapshot the host pushed, without asking the host.
    #[must_use]
    pub fn snapshot(&self) -> Option<Arc<PageSnapshot>> {
        self.with_state(|page| page.and_then(|p| p.snapshot.clone()))
    }

    /// This client's role, `None` once the page closed.
    #[must_use]
    pub fn role(&self) -> Option<Role> {
        self.with_state(|page| page.and_then(|p| p.role))
    }

    /// This client's controller epoch, while it controls the page.
    #[must_use]
    pub fn epoch(&self) -> Option<ControllerEpoch> {
        self.with_state(|page| page.and_then(|p| p.epoch))
    }

    /// Why the page closed, once it has.
    #[must_use]
    pub fn closed(&self) -> Option<CloseReason> {
        self.with_state(|page| page.and_then(|p| p.closed))
    }

    fn controller_epoch(&self) -> Result<ControllerEpoch, ProxyError> {
        self.epoch().ok_or(ProxyError::NotController)
    }

    /// Copies the newest frame into the handle's reused buffer, if one arrived since the last
    /// call. Moves to a newly announced ring first.
    pub fn read_frame(&mut self) -> Option<Frame<'_>> {
        let (pending, scale_milli) = {
            let mut state = lock(&self.inner.state);
            let page = state.pages.get_mut(&self.page)?;
            (page.pending_ring.take(), page.scale_milli)
        };
        if let Some((announcement, fd)) = pending {
            match FrameRingReader::attach(fd) {
                Ok(reader) if reader.geometry().generation == announcement.geometry.generation => {
                    self.reader = Some(reader);
                }
                // A ring that does not match its announcement is ignored.
                Ok(_) | Err(_) => {}
            }
        }
        let reader = self.reader.as_mut()?;
        match reader.read_latest(&mut self.buf) {
            ReadOutcome::Frame { frame_no } => Some(Frame {
                frame_no,
                geometry: reader.geometry(),
                scale_milli,
                bgra: &self.buf,
            }),
            ReadOutcome::Unchanged | ReadOutcome::Contended => None,
        }
    }

    /// The address of the reused frame buffer, for tests that prove it is reused.
    #[doc(hidden)]
    #[must_use]
    pub fn frame_buffer_ptr(&self) -> *const u8 {
        self.buf.as_ptr()
    }

    /// Loads `url`.
    ///
    /// # Errors
    ///
    /// [`ProxyError::NotController`] without control, or a transport error. The host reports a
    /// refusal as a `Rejected` event.
    pub fn navigate(&self, url: &str) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::Navigate {
            page: self.page,
            epoch,
            url: url.to_owned(),
        })
    }

    /// Sends one input event with the next sequence number and returns that number.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn input(&mut self, event: InputEvent) -> Result<InputSeq, ProxyError> {
        let epoch = self.controller_epoch()?;
        let seq = InputSeq(self.next_seq);
        self.next_seq += 1;
        self.inner.send(&ClientToHost::Input(InputEnvelope {
            page: self.page,
            epoch,
            seq,
            event,
        }))?;
        Ok(seq)
    }

    /// Resizes the page; the host announces a new ring that [`PageHandle::read_frame`] follows.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn resize(&self, width: u32, height: u32, scale_milli: u32) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::Resize {
            page: self.page,
            epoch,
            width,
            height,
            scale_milli,
        })
    }

    /// Hands `document` a blob, dropped by the host unless `document` is still committed at
    /// `expected_origin`.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn set_document_blob(
        &self,
        document: DocumentId,
        expected_origin: &str,
        blob: OpaqueBlob,
    ) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::SetDocumentBlob {
            page: self.page,
            epoch,
            document,
            expected_origin: expected_origin.to_owned(),
            blob,
        })
    }

    /// Runs `source` in `document`, which must still be committed at `expected_origin`.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses the sender, or a transport error.
    pub fn execute_js(
        &self,
        document: DocumentId,
        expected_origin: &str,
        world: ScriptWorld,
        source: &str,
        timeout_ms: u32,
    ) -> Result<JsOutcome, ProxyError> {
        let epoch = self.controller_epoch()?;
        let request = self.inner.request_id();
        let reply = self.inner.call(
            request,
            &ClientToHost::ExecuteJs(ExecuteJs {
                request,
                page: self.page,
                epoch,
                document,
                expected_origin: expected_origin.to_owned(),
                world,
                source: source.to_owned(),
                timeout_ms,
            }),
        )?;
        match reply {
            HostToClient::JsResult { outcome, .. } => Ok(outcome),
            _ => Err(ProxyError::UnexpectedReply),
        }
    }

    /// Sends one CDP command and waits for its outcome.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::execute_js`].
    pub fn cdp(&self, method: &str, params: serde_json::Value) -> Result<CdpOutcome, ProxyError> {
        let epoch = self.controller_epoch()?;
        let request = self.inner.request_id();
        let reply = self.inner.call(
            request,
            &ClientToHost::Cdp(CdpRequest {
                request,
                page: self.page,
                epoch,
                method: method.to_owned(),
                params,
            }),
        )?;
        match reply {
            HostToClient::CdpResult { outcome, .. } => Ok(outcome),
            _ => Err(ProxyError::UnexpectedReply),
        }
    }

    /// Answers a dialog.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn reply_dialog(
        &self,
        id: DialogId,
        accept: bool,
        text: Option<String>,
    ) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::DialogReply(DialogReply {
            id,
            epoch,
            accept,
            text,
        }))
    }

    /// Answers a picker; empty `paths` cancels it.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn reply_picker(&self, id: PickerId, paths: Vec<String>) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner
            .send(&ClientToHost::PickerReply(PickerReply { id, epoch, paths }))
    }

    /// Opens (or reuses and refreshes) the page's DevTools companion, inspecting the element at
    /// `inspect_at` (view coordinates) when given. The host answers with `DevToolsAttached` and
    /// the companion's frame ring; [`Self::devtools`] then gives a handle on it.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn open_devtools(&self, inspect_at: Option<(f32, f32)>) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::OpenDevTools {
            page: self.page,
            epoch,
            inspect_at,
        })
    }

    /// Closes the page's DevTools companion.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn close_devtools(&self) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::CloseDevTools {
            page: self.page,
            epoch,
        })
    }

    /// A handle on this page's DevTools companion, once the host announced it.
    #[must_use]
    pub fn devtools(&self) -> Option<PageHandle> {
        let companion = {
            let state = lock(&self.inner.state);
            state
                .pages
                .iter()
                .find(|(_, p)| p.parent == Some(self.page) && p.closed.is_none())
                .map(|(id, _)| *id)
        }?;
        HostProxy {
            inner: Arc::clone(&self.inner),
        }
        .devtools_handle(companion)
        .ok()
    }

    /// For a DevTools companion: the page it inspects.
    #[must_use]
    pub fn devtools_parent(&self) -> Option<PageId> {
        self.with_state(|page| page.and_then(|p| p.parent))
    }

    /// Answers a right-click menu: `Some(command)` runs that enabled command (Inspect opens
    /// DevTools on the menu's point), `None` cancels it.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn reply_menu(&self, id: MenuId, command: Option<i32>) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner
            .send(&ClientToHost::ContextMenuReply(ContextMenuReply {
                id,
                epoch,
                command,
            }))
    }

    /// Sends a command built from this client's current controller epoch.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn send_with_epoch(
        &self,
        build: impl FnOnce(PageId, ControllerEpoch) -> ClientToHost,
    ) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&build(self.page, epoch))
    }

    /// Closes the page for every client.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn close(mut self) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.detached = true;
        self.inner.send(&ClientToHost::ClosePage {
            page: self.page,
            epoch,
        })
    }

    /// Discards the page at once to reclaim memory.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn evict(mut self) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.detached = true;
        self.inner.send(&ClientToHost::EvictPage {
            page: self.page,
            epoch,
        })
    }
}

impl Drop for PageHandle {
    fn drop(&mut self) {
        let last = {
            let mut state = lock(&self.inner.state);
            let last = match state.pages.get_mut(&self.page) {
                Some(page) => {
                    page.handles = page.handles.saturating_sub(1);
                    page.handles == 0
                }
                None => true,
            };
            if last {
                state.pages.remove(&self.page);
            }
            last
        };
        // Detach only: the page outlives this client.
        if last && !self.detached {
            let _ = self.inner.send(&ClientToHost::Detach { page: self.page });
        }
    }
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
