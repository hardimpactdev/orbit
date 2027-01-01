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
//!   [`PageHandle::take_frame_snapshot`] hands it over as a tightly packed [`FrameSnapshot`]
//!   whose generation rises with every snapshot the handle takes, across ring swaps (a ring's
//!   own frame numbers start again with each resize).
//! - **Edit commands.** [`PageHandle::execute_edit_command`] runs Copy, Cut, Paste, Select All,
//!   Undo or Redo in the page; the host refuses Copy and Cut while the page is
//!   credential-locked.
//! - Dropping a [`PageHandle`] sends `Detach` and nothing else. A live page is destroyed only by
//!   an explicit [`PageHandle::close`] or [`PageHandle::evict`].
//! - **DevTools.** [`PageHandle::open_devtools`] (or choosing Inspect in a right-click menu,
//!   [`PageHandle::reply_menu`]) makes the host announce the page's DevTools companion with
//!   `DevToolsAttached` *before* its frame ring, so the receive thread caches the companion as a
//!   page this client controls (with the parent's epoch) and keeps its ring.
//!   [`HostProxy::devtools_handle`] and [`PageHandle::devtools`] then give a usable handle on it.
//! - **Cursor.** The host sends the page's cursor on every attach and on every change; the
//!   receive thread caches it for [`PageHandle::cursor`] and also queues the change as an event.
//! - **Document blob.** A controller's `Attached` carries the committed document's blob, if it
//!   has one; [`PageHandle::document_blob`] returns it. The host does not acknowledge
//!   [`PageHandle::set_document_blob`], so the cache holds only what an attach recovered. It is
//!   cleared when a new document commits, when control is revoked or given up (an observer
//!   attach), when the page closes, and when the connection closes.
//! - **Credentials.** [`PageHandle::fill_credential`] writes one credential through the host's
//!   atomic fill and waits for its result, which must name this page. The credential travels only
//!   inside [`CredentialSecret`], whose `Debug` output never shows it.
//!   [`PageHandle::credential_locked`] reads the lock from the cached snapshot; while it is set
//!   the host refuses scripts, DevTools and most CDP (`ProxyError::Rejected(CredentialLocked)`).
//! - **Input gate.** Input and edit commands share one `InputSeq`. Every [`PageClient`] of a
//!   page shares one gate: allocating a sequence number and sending `Input`, `EditCommand` or
//!   `Cdp` happen under it, and so does sealing, so nothing slips between a seal's `through` and
//!   the seal. The receive thread records each page's highest acknowledged and highest resolved
//!   (`InputAck` or `InputRejected`) input. [`PageClient::freeze_and_seal_input`] freezes the gate
//!   (later input, edit commands and CDP fail with [`ProxyError::InputFrozen`]), waits until every
//!   input already sent is resolved, and seals the host at the last acknowledged one;
//!   [`PageClient::reclaim_controller_and_unfreeze`] takes control again under a new epoch and
//!   reopens the gate.
//! - **Read-only.** [`HostProxy::set_read_only`] makes the whole connection an observer: the
//!   host refuses its page creation, controller attaches, shutdown and every mutation.

use crate::FrameSnapshot;
use crate::ipc::{
    self, Connection, FrameRingReader, IpcError, PeerIdentity, PeerRequirement, ReadOutcome,
    RingGeometry, ShutdownHandle,
};
use conn_web_proto::{
    CdpOutcome, CdpRequest, ClientToHost, CloseReason, ContextMenuReply, ControllerEpoch,
    CredentialField, CredentialSecret, CredentialTarget, Cursor, DialogId, DialogReply,
    DocumentBlob, DocumentId, EditCommand, ExecuteJs, FillCredential, FillCredentialOutcome,
    FrameRingAnnouncement, Hello, HiddenMode, HostToClient, InputEnvelope, InputEvent, InputSeq,
    JsOutcome, MenuId, OpaqueBlob, PageId, PagePolicy, PageSnapshot, PickerId, PickerReply,
    Preamble, ProfileSelector, RejectReason, ReplayId, RequestId, Role, ScriptTokenTemplate,
    ScriptWorld, ShutdownReason,
};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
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
    /// The page's input is frozen for a handover ([`PageClient::freeze_and_seal_input`]).
    #[error("the page's input is frozen")]
    InputFrozen,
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
    /// The cursor the page last asked for.
    cursor: Cursor,
    /// The committed document's blob, as a controller attach recovered it.
    document_blob: Option<DocumentBlob>,
    /// The highest input the host acknowledged in this client's current epoch.
    acked: u64,
    /// The highest input the host acknowledged or refused.
    resolved: u64,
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
    /// Signalled whenever the receive thread changed [`Self::state`].
    changed: Arc<Condvar>,
    /// Each page's input gate, shared by every [`PageClient`] of the page.
    gates: Mutex<HashMap<PageId, Arc<Mutex<InputGate>>>>,
    /// An independent handle on the socket: [`HostProxy::disconnect`] closes it without the
    /// sender's lock, so it works while another clone is blocked writing.
    closer: ShutdownHandle,
    /// Who the host is, as authentication found it.
    peer: PeerIdentity,
    state: Arc<Mutex<State>>,
    events: Mutex<Receiver<HostToClient>>,
    next_request: AtomicU64,
    timeout: Duration,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Ends the receive thread; the host detaches whatever this client still held.
        self.closer.shutdown();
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

    /// The page's input gate.
    fn gate(&self, page: PageId) -> Arc<Mutex<InputGate>> {
        Arc::clone(lock(&self.gates).entry(page).or_default())
    }

    /// Sends `message` and waits for the reply that carries `request`.
    fn call(&self, request: RequestId, message: &ClientToHost) -> Result<HostToClient, ProxyError> {
        let rx = self.start_call(request, message)?;
        self.finish_call(request, &rx, self.timeout)
    }

    /// Registers the waiter for `request` and sends `message`.
    fn start_call(
        &self,
        request: RequestId,
        message: &ClientToHost,
    ) -> Result<Receiver<HostToClient>, ProxyError> {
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
        Ok(rx)
    }

    /// Waits up to `timeout` for the reply to a [`Self::start_call`].
    fn finish_call(
        &self,
        request: RequestId,
        rx: &Receiver<HostToClient>,
        timeout: Duration,
    ) -> Result<HostToClient, ProxyError> {
        match rx.recv_timeout(timeout) {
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

/// A connection to the persistent CEF host. Clones share the connection; it closes when the
/// last clone drops.
#[derive(Clone)]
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
        let closer = conn.shutdown_handle()?;
        let peer = conn.peer().clone();
        let state = Arc::new(Mutex::new(State::default()));
        let changed = Arc::new(Condvar::new());
        let (events_tx, events_rx) = mpsc::channel();
        let thread_state = Arc::clone(&state);
        let thread_changed = Arc::clone(&changed);
        std::thread::Builder::new()
            .name("conn-web-host-proxy".into())
            .spawn(move || receive_loop(receiver, &thread_state, &thread_changed, &events_tx))
            .map_err(IpcError::Io)?;
        Ok(Self {
            inner: Arc::new(Inner {
                sender: Mutex::new(conn),
                changed,
                gates: Mutex::new(HashMap::new()),
                closer,
                peer,
                state,
                events: Mutex::new(events_rx),
                next_request: AtomicU64::new(1),
                timeout: DEFAULT_REPLY_TIMEOUT,
            }),
        })
    }

    /// This connection, whose requests wait at most `timeout` for a reply.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_reply_timeout(mut self, timeout: Duration) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.timeout = timeout;
        }
        self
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
        Ok(PageHandle::new(Arc::clone(&self.inner), snapshot.page))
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
        Ok(PageHandle::new(Arc::clone(&self.inner), page))
    }

    /// Makes this connection read-only (an observer of every page it attaches to), or lifts
    /// that, and waits for the host to confirm.
    ///
    /// # Errors
    ///
    /// [`ProxyError::UnexpectedReply`] when the host confirms another mode, or a transport error.
    pub fn set_read_only(&self, read_only: bool) -> Result<(), ProxyError> {
        let request = self.inner.request_id();
        match self.inner.call(
            request,
            &ClientToHost::SetConnectionReadOnly { request, read_only },
        )? {
            HostToClient::ConnectionReadOnlySet { read_only: set, .. } if set == read_only => {
                Ok(())
            }
            _ => Err(ProxyError::UnexpectedReply),
        }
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

    /// Closes the connection to the host from any thread, without waiting for anything: the
    /// socket is shut down both ways through an independent handle, never through the sender's
    /// lock, so a clone blocked writing fails at once instead of holding it up. The receive
    /// thread ends, pending requests fail, and the host detaches this client's pages (it keeps
    /// them for its disconnect grace). Nothing is sent. Idempotent.
    pub fn disconnect(&self) {
        self.inner.closer.shutdown();
    }

    /// The host as authentication found it: its process id at connect time, and its code
    /// directory hash when the Security framework reported one.
    #[must_use]
    pub fn peer(&self) -> &PeerIdentity {
        &self.inner.peer
    }

    /// Why the connection closed, once it has.
    #[must_use]
    pub fn closed(&self) -> Option<ProxyError> {
        lock(&self.inner.state).closed.map(ProxyClosed::error)
    }
}

fn receive_loop(
    mut conn: Connection,
    state: &Mutex<State>,
    changed: &Condvar,
    events: &Sender<HostToClient>,
) {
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
        let event = apply(state, message, received.fd);
        changed.notify_all();
        if let Some(event) = event
            && events.send(event).is_err()
        {
            break ProxyClosed::Disconnected;
        }
    };
    {
        let mut state = lock(state);
        state.closed = Some(closed);
        // Dropping the waiters wakes every pending request with the close reason.
        state.waiters.clear();
        // A closed connection holds no document secrets.
        for page in state.pages.values_mut() {
            page.document_blob = None;
        }
    }
    changed.notify_all();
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
            document_blob,
        } => {
            let page = state.pages.entry(snapshot.page).or_default();
            // A new controller epoch starts with nothing acknowledged.
            if role == Role::Controller && page.epoch != epoch {
                page.acked = 0;
            }
            page.role = Some(role);
            page.epoch = epoch;
            page.closed = None;
            page.scale_milli = snapshot.frame.map_or(page.scale_milli, |f| f.scale_milli);
            // Only a controller holds the blob, and only for the document it names.
            page.document_blob = document_blob.filter(|blob| {
                role == Role::Controller && snapshot.document == Some(blob.document)
            });
            page.snapshot = Some(Arc::new(snapshot.clone()));
            // The blob stays in the cache; the reply carries none of it.
            let reply = HostToClient::Attached {
                request,
                role,
                epoch,
                snapshot,
                document_blob: None,
            };
            reply_to(&mut state, request, reply)
        }
        HostToClient::CursorChanged { page, cursor } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.cursor = cursor;
            }
            Some(HostToClient::CursorChanged { page, cursor })
        }
        HostToClient::DocumentCommitted(commit) => {
            if let Some(state_page) = state.pages.get_mut(&commit.page)
                && state_page
                    .document_blob
                    .as_ref()
                    .is_some_and(|blob| blob.document != commit.document)
            {
                state_page.document_blob = None;
            }
            Some(HostToClient::DocumentCommitted(commit))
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
                state_page.document_blob = None;
            }
            Some(HostToClient::ControlRevoked { page, epoch })
        }
        HostToClient::PageClosed { page, reason } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.closed = Some(reason);
                state_page.role = None;
                state_page.epoch = None;
                state_page.pending_ring = None;
                state_page.document_blob = None;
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
        HostToClient::FillCredentialResult {
            req_id,
            page,
            outcome,
        } => reply_to(
            &mut state,
            req_id,
            HostToClient::FillCredentialResult {
                req_id,
                page,
                outcome,
            },
        ),
        HostToClient::InputAck { page, seq } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.acked = state_page.acked.max(seq.0);
                state_page.resolved = state_page.resolved.max(seq.0);
            }
            Some(HostToClient::InputAck { page, seq })
        }
        HostToClient::InputRejected {
            page,
            epoch,
            seq,
            reason,
            detail,
        } => {
            if let Some(state_page) = state.pages.get_mut(&page) {
                state_page.resolved = state_page.resolved.max(seq.0);
            }
            Some(HostToClient::InputRejected {
                page,
                epoch,
                seq,
                reason,
                detail,
            })
        }
        HostToClient::InputSealed {
            request,
            page,
            epoch,
            through,
        } => reply_to(
            &mut state,
            request,
            HostToClient::InputSealed {
                request,
                page,
                epoch,
                through,
            },
        ),
        HostToClient::ConnectionReadOnlySet { request, read_only } => reply_to(
            &mut state,
            request,
            HostToClient::ConnectionReadOnlySet { request, read_only },
        ),
        HostToClient::HandoverReplayFinalized {
            request,
            page,
            handover_nonce,
        } => reply_to(
            &mut state,
            request,
            HostToClient::HandoverReplayFinalized {
                request,
                page,
                handover_nonce,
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

/// Bytes per BGRA pixel.
const BYTES_PER_PIXEL: usize = 4;

impl Frame<'_> {
    /// The frame as a tightly packed [`FrameSnapshot`] (`width * 4` bytes per row) of
    /// `generation`: a straight copy when the rows are already tight, row by row when they are
    /// padded. `None` when the geometry is empty, a row is shorter than its pixels, the size
    /// overflows, or `bgra` is too short for its rows (the last row needs no padding).
    #[must_use]
    pub fn to_snapshot_with_generation(&self, generation: u64) -> Option<FrameSnapshot> {
        let RingGeometry {
            width,
            height,
            stride,
            ..
        } = self.geometry;
        let row = usize::try_from(width).ok()?.checked_mul(BYTES_PER_PIXEL)?;
        let stride = usize::try_from(stride).ok()?;
        let rows = usize::try_from(height).ok()?;
        if row == 0 || rows == 0 || stride < row {
            return None;
        }
        let tight = row.checked_mul(rows)?;
        // The last row needs only its pixels, not its padding.
        let needed = stride.checked_mul(rows - 1)?.checked_add(row)?;
        if self.bgra.len() < needed {
            return None;
        }
        let bgra = if stride == row {
            self.bgra[..tight].to_vec()
        } else {
            let mut packed = Vec::with_capacity(tight);
            for y in 0..rows {
                let start = y * stride;
                packed.extend_from_slice(&self.bgra[start..start + row]);
            }
            packed
        };
        Some(FrameSnapshot {
            generation,
            width,
            height,
            bgra,
        })
    }
}

/// A client's attachment to one page. Dropping the last handle for a page sends `Detach`, never
/// a close. Attaching again (for example to take control) gives another handle on the same
/// attachment; the role and epoch are the connection's, shared by every handle.
///
/// Every command that needs no frame reader lives on [`PageClient`], which the handle derefs to
/// and hands out with [`PageHandle::client`], so a blocking request (CDP, JavaScript, a credential
/// fill) never has to hold whatever lock guards the handle's frame reader.
pub struct PageHandle {
    client: PageClient,
    reader: Option<FrameRingReader>,
    buf: Vec<u8>,
    /// The generation of the last [`PageHandle::take_frame_snapshot`].
    snapshot_generation: u64,
    detached: bool,
}

/// A page's input gate: its input sequence and whether it is frozen. Every sequenced send and
/// every seal of the page happens while holding it.
#[derive(Debug)]
struct InputGate {
    /// The next input's sequence number.
    next_seq: u64,
    /// Frozen for a handover: input, edit commands and CDP are refused.
    frozen: bool,
    /// The focus the page was given while frozen ([`PageClient::set_focus`]).
    focus: Option<bool>,
}

impl Default for InputGate {
    fn default() -> Self {
        Self {
            next_seq: 1,
            frozen: false,
            focus: None,
        }
    }
}

impl InputGate {
    /// The last sequence number handed out (0 before the first).
    fn last_sent(&self) -> InputSeq {
        InputSeq(self.next_seq.saturating_sub(1))
    }
}

/// The commands of one attached page, without its frame reader. Clones share the page's input
/// gate (its sequence) and never detach the page: only the [`PageHandle`] they came from does.
#[derive(Clone)]
pub struct PageClient {
    inner: Arc<Inner>,
    page: PageId,
    gate: Arc<Mutex<InputGate>>,
}

impl std::fmt::Debug for PageClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageClient")
            .field("page", &self.page)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for PageHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageHandle")
            .field("page", &self.client.page)
            .finish_non_exhaustive()
    }
}

impl std::ops::Deref for PageHandle {
    type Target = PageClient;

    fn deref(&self) -> &PageClient {
        &self.client
    }
}

impl PageHandle {
    fn new(inner: Arc<Inner>, page: PageId) -> Self {
        let gate = inner.gate(page);
        Self {
            client: PageClient { inner, page, gate },
            reader: None,
            buf: Vec::new(),
            snapshot_generation: 0,
            detached: false,
        }
    }

    /// A cloneable handle on the page's commands, for another thread.
    #[must_use]
    pub fn client(&self) -> PageClient {
        self.client.clone()
    }

    /// Copies the newest frame into the handle's reused buffer, if one arrived since the last
    /// call. Moves to a newly announced ring first.
    pub fn read_frame(&mut self) -> Option<Frame<'_>> {
        let (pending, scale_milli) = {
            let mut state = lock(&self.client.inner.state);
            let page = state.pages.get_mut(&self.client.page)?;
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

    /// The newest frame, if one arrived since the last read, as a tightly packed
    /// [`FrameSnapshot`]. Its generation is one above the previous snapshot this handle took,
    /// whatever ring it came from, so a resize never makes a newer frame look older.
    pub fn take_frame_snapshot(&mut self) -> Option<FrameSnapshot> {
        let next = self.snapshot_generation.checked_add(1)?;
        let snapshot = self.read_frame()?.to_snapshot_with_generation(next)?;
        self.snapshot_generation = next;
        Some(snapshot)
    }

    /// The address of the reused frame buffer, for tests that prove it is reused.
    #[doc(hidden)]
    #[must_use]
    pub fn frame_buffer_ptr(&self) -> *const u8 {
        self.buf.as_ptr()
    }

    /// Closes the page for every client.
    ///
    /// # Errors
    ///
    /// As [`PageClient::navigate`].
    pub fn close(mut self) -> Result<(), ProxyError> {
        let epoch = self.client.controller_epoch()?;
        self.detached = true;
        self.client.inner.send(&ClientToHost::ClosePage {
            page: self.client.page,
            epoch,
        })
    }

    /// Discards the page at once to reclaim memory.
    ///
    /// # Errors
    ///
    /// As [`PageClient::navigate`].
    pub fn evict(mut self) -> Result<(), ProxyError> {
        let epoch = self.client.controller_epoch()?;
        self.detached = true;
        self.client.inner.send(&ClientToHost::EvictPage {
            page: self.client.page,
            epoch,
        })
    }
}

impl PageClient {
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

    /// Runs a standard edit command in the page's focused frame, as the next input of the
    /// page's sequence, and returns its sequence number.
    ///
    /// # Errors
    ///
    /// As [`Self::input`]. The host answers `InputAck` or `InputRejected` (Copy and Cut on a
    /// credential-locked page: `CredentialLocked`; a closed or frameless view: `BackendFailed`).
    pub fn execute_edit_command(&self, command: EditCommand) -> Result<InputSeq, ProxyError> {
        self.sequenced(|page, epoch, seq| ClientToHost::EditCommand {
            page,
            epoch,
            command,
            seq,
            replay_id: None,
        })
    }

    /// Replays an edit command another controller sent during a handover: the host applies
    /// `replay` at most once per page until [`Self::finalize_handover_replay`].
    ///
    /// # Errors
    ///
    /// As [`Self::input`].
    pub fn replay_edit_command(
        &self,
        command: EditCommand,
        replay: ReplayId,
    ) -> Result<InputSeq, ProxyError> {
        self.sequenced(|page, epoch, seq| ClientToHost::EditCommand {
            page,
            epoch,
            command,
            seq,
            replay_id: Some(replay),
        })
    }

    /// Allocates the next sequence number and sends `build`'s message, both under the gate.
    fn sequenced(
        &self,
        build: impl FnOnce(PageId, ControllerEpoch, InputSeq) -> ClientToHost,
    ) -> Result<InputSeq, ProxyError> {
        let mut gate = lock(&self.gate);
        if gate.frozen {
            return Err(ProxyError::InputFrozen);
        }
        let epoch = self.controller_epoch()?;
        let seq = InputSeq(gate.next_seq);
        self.inner.send(&build(self.page, epoch, seq))?;
        gate.next_seq += 1;
        Ok(seq)
    }

    /// The highest input the host acknowledged in this client's epoch, and the highest it
    /// acknowledged or refused.
    #[must_use]
    pub fn input_progress(&self) -> (InputSeq, InputSeq) {
        self.with_state(|page| {
            page.map_or((InputSeq(0), InputSeq(0)), |p| {
                (InputSeq(p.acked), InputSeq(p.resolved))
            })
        })
    }

    /// Whether the host still has the page, as far as this client heard, and is there itself.
    #[must_use]
    pub fn is_open(&self) -> bool {
        lock(&self.inner.state).closed.is_none() && self.with_state(|page| page.is_some())
    }

    /// Seals the page's input at `through` (at most the last acknowledged input) and waits up to
    /// `timeout` for the host's barrier. Holds the gate while it sends.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses or its barrier fails (the epoch stays
    /// sealed), [`ProxyError::Timeout`], or a transport error.
    pub fn seal_input(&self, through: InputSeq, timeout: Duration) -> Result<InputSeq, ProxyError> {
        let rx = {
            let _gate = lock(&self.gate);
            self.start_seal(through)?
        };
        self.finish_seal(&rx, timeout)
    }

    fn start_seal(
        &self,
        through: InputSeq,
    ) -> Result<(RequestId, Receiver<HostToClient>), ProxyError> {
        let epoch = self.controller_epoch()?;
        let request = self.inner.request_id();
        let rx = self.inner.start_call(
            request,
            &ClientToHost::SealInput {
                request,
                page: self.page,
                epoch,
                through,
            },
        )?;
        Ok((request, rx))
    }

    fn finish_seal(
        &self,
        (request, rx): &(RequestId, Receiver<HostToClient>),
        timeout: Duration,
    ) -> Result<InputSeq, ProxyError> {
        match self.inner.finish_call(*request, rx, timeout)? {
            HostToClient::InputSealed { page, through, .. } if page == self.page => Ok(through),
            _ => Err(ProxyError::UnexpectedReply),
        }
    }

    /// Freezes the page's outbound input, edit commands and CDP, waits until the host resolved
    /// every input already sent (`InputAck` or `InputRejected`), then seals the host's input at
    /// the last acknowledged one and returns it. The whole call takes at most `timeout`. The
    /// gate stays frozen whatever happens, until [`Self::reclaim_controller_and_unfreeze`] or
    /// [`Self::unfreeze`].
    ///
    /// # Errors
    ///
    /// [`ProxyError::Timeout`] when inputs stay unresolved or the barrier does not answer in
    /// time, [`ProxyError::Rejected`] when the host refuses the seal, or a transport error.
    pub fn freeze_and_seal_input(&self, timeout: Duration) -> Result<InputSeq, ProxyError> {
        let deadline = Instant::now() + timeout;
        let mut gate = lock(&self.gate);
        gate.frozen = true;
        let sent = gate.last_sent();
        // Every input already sent resolves before the seal names its `through`. The gate stays
        // held: nothing else is sent meanwhile, and nothing is waiting to be.
        let through = {
            let mut state = lock(&self.inner.state);
            loop {
                if let Some(closed) = state.closed {
                    return Err(closed.error());
                }
                let page = state.pages.get(&self.page);
                if page.is_none_or(|p| p.resolved >= sent.0) {
                    break InputSeq(page.map_or(0, |p| p.acked));
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ProxyError::Timeout);
                }
                state = self
                    .inner
                    .changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        };
        let call = self.start_seal(through)?;
        drop(gate);
        self.finish_seal(&call, deadline.saturating_duration_since(Instant::now()))
    }

    /// Reopens a frozen gate without asking the host for anything.
    pub fn unfreeze(&self) {
        lock(&self.gate).frozen = false;
    }

    /// Whether the page's input gate is frozen.
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        lock(&self.gate).frozen
    }

    /// Takes control of the page again under a new epoch (the sealed one stays sealed in the
    /// host) and reopens the gate. Returns the new epoch.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses the attach, or a transport error; the gate
    /// stays frozen then.
    pub fn reclaim_controller_and_unfreeze(&self) -> Result<ControllerEpoch, ProxyError> {
        // The gate is not held while the host answers, however long that takes: an input that comes
        // now is refused, and waits for nothing.
        let epoch = self.attach_controller()?;
        let mut gate = lock(&self.gate);
        // Everything sent under the old epoch is settled or moot now.
        let sent = gate.last_sent();
        if let Some(page) = lock(&self.inner.state).pages.get_mut(&self.page) {
            page.resolved = page.resolved.max(sent.0);
            page.acked = 0;
        }
        gate.frozen = false;
        Ok(epoch)
    }

    /// Takes control of the page (`Attach` as controller), which revokes the current controller,
    /// and returns the new epoch. The page's handles keep working under it.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses (a read-only connection: `NotController`),
    /// or a transport error.
    pub fn promote_to_controller(&self) -> Result<ControllerEpoch, ProxyError> {
        let _gate = lock(&self.gate);
        self.attach_controller()
    }

    fn attach_controller(&self) -> Result<ControllerEpoch, ProxyError> {
        let request = self.inner.request_id();
        let reply = self.inner.call(
            request,
            &ClientToHost::Attach {
                request,
                page: self.page,
                role: Role::Controller,
            },
        )?;
        match reply {
            HostToClient::Attached {
                epoch: Some(epoch),
                role: Role::Controller,
                ..
            } => Ok(epoch),
            _ => Err(ProxyError::UnexpectedReply),
        }
    }

    /// Forgets the replay ids the host holds for `handover_nonce` on this page.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses the sender, or a transport error.
    pub fn finalize_handover_replay(&self, handover_nonce: u64) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        let request = self.inner.request_id();
        match self.inner.call(
            request,
            &ClientToHost::FinalizeHandoverReplay {
                request,
                page: self.page,
                epoch,
                handover_nonce,
            },
        )? {
            HostToClient::HandoverReplayFinalized {
                page,
                handover_nonce: nonce,
                ..
            } if page == self.page && nonce == handover_nonce => Ok(()),
            _ => Err(ProxyError::UnexpectedReply),
        }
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
    ///
    /// [`ProxyError::InputFrozen`] while the gate is frozen.
    pub fn input(&self, event: InputEvent) -> Result<InputSeq, ProxyError> {
        self.sequenced(|page, epoch, seq| {
            ClientToHost::Input(InputEnvelope {
                page,
                epoch,
                seq,
                event,
                replay_id: None,
            })
        })
    }

    /// Gives the page keyboard focus, or takes it. While the gate is frozen it is only kept
    /// ([`Self::send_kept_focus`]).
    ///
    /// # Errors
    ///
    /// As [`Self::input`].
    pub fn set_focus(&self, focused: bool) -> Result<(), ProxyError> {
        {
            let mut gate = lock(&self.gate);
            if gate.frozen {
                gate.focus = Some(focused);
                return Ok(());
            }
        }
        self.input(InputEvent::Focus { focused }).map(drop)
    }

    /// Sends the focus the page was given last while it was frozen, if any.
    ///
    /// # Errors
    ///
    /// As [`Self::input`].
    pub fn send_kept_focus(&self) -> Result<(), ProxyError> {
        let kept = lock(&self.gate).focus.take();
        kept.map_or(Ok(()), |focused| self.set_focus(focused))
    }

    /// Replays one input event another controller sent during a handover: the host applies
    /// `replay` at most once per page until [`Self::finalize_handover_replay`].
    ///
    /// # Errors
    ///
    /// As [`Self::input`].
    pub fn replay_input(
        &self,
        event: InputEvent,
        replay: ReplayId,
    ) -> Result<InputSeq, ProxyError> {
        self.sequenced(|page, epoch, seq| {
            ClientToHost::Input(InputEnvelope {
                page,
                epoch,
                seq,
                event,
                replay_id: Some(replay),
            })
        })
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

    /// Hands `document` a blob of at most [`conn_web_proto::MAX_DOCUMENT_BLOB_BYTES`], dropped by
    /// the host unless `document` is still committed at `expected_origin`. The host keeps the
    /// previous blob when it refuses one (a `Rejected` event). Nothing acknowledges a write, so
    /// [`Self::document_blob`] does not change.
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

    /// The committed document's blob as this controller's attach recovered it: a controller that
    /// reattaches after a restart gets back the blob it handed the document. `None` for an
    /// observer, and once the document changed, control moved, the page closed or the connection
    /// closed.
    #[must_use]
    pub fn document_blob(&self) -> Option<(DocumentId, OpaqueBlob)> {
        self.with_state(|page| {
            page.and_then(|p| p.document_blob.clone())
                .map(|blob| (blob.document, blob.blob))
        })
    }

    /// The cursor the page asks for, as the host last reported it.
    #[must_use]
    pub fn cursor(&self) -> Cursor {
        self.with_state(|page| page.map_or_else(Cursor::default, |p| p.cursor))
    }

    /// Goes back one history entry.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn go_back(&self) -> Result<(), ProxyError> {
        self.history(-1)
    }

    /// Goes forward one history entry.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn go_forward(&self) -> Result<(), ProxyError> {
        self.history(1)
    }

    /// Reloads the page.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn reload(&self) -> Result<(), ProxyError> {
        self.history(0)
    }

    fn history(&self, delta: i32) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::History {
            page: self.page,
            epoch,
            delta,
        })
    }

    /// Shows or hides the page; `mode` says what hiding does, and switches a hidden page.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn set_visible(&self, visible: bool, mode: HiddenMode) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::SetVisible {
            page: self.page,
            epoch,
            visible,
            hidden_mode: mode,
        })
    }

    /// Sets the most frames per second the page paints, `1..=`
    /// [`conn_web_proto::MAX_FRAME_RATE`].
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn set_frame_rate(&self, frames_per_second: u32) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::SetFrameRate {
            page: self.page,
            epoch,
            frames_per_second,
        })
    }

    /// Replaces the page's policy. The host refuses a change of network policy mode or of a
    /// panel's origins.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn set_policy(&self, policy: PagePolicy) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::SetPolicy {
            page: self.page,
            epoch,
            policy,
        })
    }

    /// Holds the main frame to `origin`, or lifts the hold with `None`.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn set_navigation_origin(&self, origin: Option<&str>) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::SetNavigationOrigin {
            page: self.page,
            epoch,
            origin: origin.map(str::to_owned),
        })
    }

    /// Registers a token-carrying document-start script; registering its id again replaces it.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn register_script_template(
        &self,
        template: ScriptTokenTemplate,
    ) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::RegisterScriptTemplate {
            page: self.page,
            epoch,
            template,
        })
    }

    /// Removes a script template.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn unregister_script_template(&self, id: &str) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::UnregisterScriptTemplate {
            page: self.page,
            epoch,
            id: id.to_owned(),
        })
    }

    /// Chooses which CDP event domains reach this controller, replacing the previous choice.
    ///
    /// # Errors
    ///
    /// As [`PageHandle::navigate`].
    pub fn cdp_subscribe<S: Into<String>>(
        &self,
        domains: impl IntoIterator<Item = S>,
    ) -> Result<(), ProxyError> {
        let epoch = self.controller_epoch()?;
        self.inner.send(&ClientToHost::CdpSubscribe {
            page: self.page,
            epoch,
            domains: domains.into_iter().map(Into::into).collect(),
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
        let request = self.inner.request_id();
        // Sent under the gate, so a seal never overtakes it; the answer is awaited outside it.
        let rx = {
            let gate = lock(&self.gate);
            if gate.frozen {
                return Err(ProxyError::InputFrozen);
            }
            let epoch = self.controller_epoch()?;
            self.inner.start_call(
                request,
                &ClientToHost::Cdp(CdpRequest {
                    request,
                    page: self.page,
                    epoch,
                    method: method.to_owned(),
                    params,
                }),
            )?
        };
        let reply = self.inner.finish_call(request, &rx, self.inner.timeout)?;
        match reply {
            HostToClient::CdpResult { outcome, .. } => Ok(outcome),
            _ => Err(ProxyError::UnexpectedReply),
        }
    }

    /// Whether the page's committed document is credential-locked, as the newest snapshot says.
    #[must_use]
    pub fn credential_locked(&self) -> bool {
        self.snapshot().is_some_and(|s| s.credential_locked)
    }

    /// Writes `value` into `document` (still committed at `expected_origin`, an `http` or
    /// `https` origin) and waits for the outcome. With `lock_document` and any field but
    /// [`CredentialField::Username`], the host locks the document first.
    ///
    /// # Errors
    ///
    /// [`ProxyError::Rejected`] when the host refuses the sender, [`ProxyError::UnexpectedReply`]
    /// when the result names another page, or a transport error.
    pub fn fill_credential(
        &self,
        document: DocumentId,
        expected_origin: &str,
        field: CredentialField,
        target: CredentialTarget,
        value: CredentialSecret,
        lock_document: bool,
    ) -> Result<FillCredentialOutcome, ProxyError> {
        let epoch = self.controller_epoch()?;
        let req_id = self.inner.request_id();
        let reply = self.inner.call(
            req_id,
            &ClientToHost::FillCredential(FillCredential {
                req_id,
                page: self.page,
                epoch,
                document,
                expected_origin: expected_origin.to_owned(),
                field,
                target,
                value,
                lock_document,
            }),
        )?;
        match reply {
            HostToClient::FillCredentialResult { page, outcome, .. } if page == self.page => {
                Ok(outcome)
            }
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
}

impl Drop for PageHandle {
    fn drop(&mut self) {
        let last = {
            let mut state = lock(&self.client.inner.state);
            let last = match state.pages.get_mut(&self.client.page) {
                Some(page) => {
                    page.handles = page.handles.saturating_sub(1);
                    page.handles == 0
                }
                None => true,
            };
            if last {
                state.pages.remove(&self.client.page);
            }
            last
        };
        if last {
            lock(&self.client.inner.gates).remove(&self.client.page);
        }
        // Detach only: the page outlives this client.
        if last && !self.detached {
            let _ = self.client.inner.send(&ClientToHost::Detach {
                page: self.client.page,
            });
        }
    }
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
mod tests;
