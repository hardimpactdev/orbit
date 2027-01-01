//! A browser host in this process that several copies of Conn share over real sockets, for tests of
//! an update handover: every page has one controller and its epoch, input is applied in order and
//! once per replay id, and a sealed epoch takes none. It keeps the real host's rules
//! (`conn-cef-host`'s registry) for what a handover asks of it, and answers nothing else.

use super::testing::{INCARNATION, hello, snapshot};
use super::{HostView, Live, ProcessIncarnation, QuitMode, ReattachError, Router, ViewRequest};
use crate::BrowserProfile;
use crate::ipc::{Connection, IpcServer, PeerRequirement};
use crate::proxy::HostProxy;
use conn_web_proto::{
    ClientToHost, CloseReason, ControllerEpoch, EditCommand, HostToClient, InputEvent, InputSeq,
    PageId, RejectReason, ReplayId, RequestId, Role,
};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const STEP: Duration = Duration::from_secs(10);
/// How long a copy waits for an answer: shorter than the stalls of a test.
const REPLY: Duration = Duration::from_secs(2);

/// What a page took, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Applied {
    /// An input event.
    Event(InputEvent),
    /// An edit command.
    Edit(EditCommand),
}

#[derive(Default)]
struct Page {
    url: String,
    controller: Option<(usize, u64)>,
    /// Who controlled it last.
    owner: usize,
    closed: bool,
    last_epoch: u64,
    sealed: bool,
    acked: u64,
    replays: HashSet<ReplayId>,
    applied: Vec<Applied>,
    navigations: Vec<String>,
}

#[derive(Default)]
struct State {
    pages: BTreeMap<u64, Page>,
    connections: Vec<Connection>,
    refuses: HashSet<(usize, u64)>,
    held: bool,
}

struct Inner {
    dir: PathBuf,
    _root: tempfile::TempDir,
    state: Mutex<State>,
    changed: Condvar,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host. Clones are the same one.
#[derive(Clone)]
pub struct SharedHost(Arc<Inner>);

impl std::fmt::Debug for SharedHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedHost").finish_non_exhaustive()
    }
}

/// One copy's connection to the host, the first being copy 0.
#[derive(Clone)]
pub struct HostCopy {
    live: Arc<Live>,
    copy: usize,
}

impl std::fmt::Debug for HostCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HostCopy").field(&self.copy).finish()
    }
}

impl Default for SharedHost {
    fn default() -> Self {
        let root = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
        let dir = root.path().join("ns");
        let server = IpcServer::bind(&dir, PeerRequirement::SameUser)
            .unwrap_or_else(|err| panic!("bind: {err}"));
        let inner = Arc::new(Inner {
            dir,
            _root: root,
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let serving = Arc::downgrade(&inner);
        std::thread::spawn(move || {
            while let Ok(mut connection) = server.accept() {
                let Some(inner) = serving.upgrade() else {
                    return;
                };
                if connection.handshake(&hello()).is_err() {
                    continue;
                }
                let Ok(sender) = connection.try_clone() else {
                    continue;
                };
                let copy = {
                    let mut state = inner.state();
                    state.connections.push(sender);
                    inner.changed.notify_all();
                    state.connections.len() - 1
                };
                std::thread::spawn(move || serve(&inner, copy, connection));
            }
        });
        Self(inner)
    }
}

impl SharedHost {
    /// The process the pages are in, as every copy sees it.
    pub const INCARNATION: ProcessIncarnation = INCARNATION;

    /// Another copy of Conn connects.
    #[must_use]
    pub fn connect(&self) -> HostCopy {
        let copy = self.0.state().connections.len();
        let proxy = HostProxy::connect(&self.0.dir, &PeerRequirement::SameUser, &hello())
            .unwrap_or_else(|err| panic!("connect: {err}"))
            .with_reply_timeout(REPLY);
        let mut state = self.0.state();
        while state.connections.len() <= copy {
            state = self
                .0
                .changed
                .wait_timeout(state, STEP)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        let live = Arc::new(Live {
            generation: copy as u64 + 1,
            incarnation: Some(INCARNATION),
            proxy: proxy.clone(),
            session: None,
            router: Arc::new(Router::default()),
            stopped: AtomicBool::new(false),
            read_only: AtomicBool::new(false),
        });
        let router = Arc::downgrade(&live);
        std::thread::spawn(move || {
            while let Some(live) = router.upgrade() {
                match proxy.next_event(Duration::from_millis(20)) {
                    Ok(event) => live.router.route(event),
                    Err(crate::proxy::ProxyError::Timeout) => {}
                    Err(_) => return live.stop(CloseReason::Crashed, QuitMode::Detach),
                }
            }
        });
        HostCopy { live, copy }
    }

    /// What `page` took so far.
    #[must_use]
    pub fn applied(&self, page: PageId) -> Vec<Applied> {
        let state = self.0.state();
        let page = state.pages.get(&page.0);
        page.map(|page| page.applied.clone()).unwrap_or_default()
    }

    /// The text of the keys `page` took so far.
    #[must_use]
    pub fn typed(&self, page: PageId) -> String {
        let text = |applied: Applied| match applied {
            Applied::Event(InputEvent::Key { text, .. }) => text,
            _ => None,
        };
        self.applied(page).into_iter().filter_map(text).collect()
    }

    /// Whether `page` was given the focus last, or lost it.
    #[must_use]
    pub fn focused(&self, page: PageId) -> Option<bool> {
        let focus = |applied| match applied {
            Applied::Event(InputEvent::Focus { focused }) => Some(focused),
            _ => None,
        };
        self.applied(page).into_iter().filter_map(focus).next_back()
    }

    /// The copy that controls `page`, or did last: a test asks once a copy is gone.
    #[must_use]
    pub fn controller(&self, page: PageId) -> Option<usize> {
        let state = self.0.state();
        state.pages.get(&page.0).map(|page| page.owner)
    }

    /// The addresses `page` was sent to since it was made.
    #[must_use]
    pub fn navigations(&self, page: PageId) -> Vec<String> {
        let state = self.0.state();
        let page = state.pages.get(&page.0);
        page.map(|page| page.navigations.clone())
            .unwrap_or_default()
    }

    /// How many pages were made.
    #[must_use]
    pub fn pages(&self) -> usize {
        self.0.state().pages.len()
    }

    /// Refuses `copy` the control of `page` from now on.
    pub fn refuse(&self, copy: usize, page: PageId) {
        self.0.state().refuses.insert((copy, page.0));
    }

    /// Drops the connection of `copy`, as the host does with a client that reads nothing.
    pub fn evict(&self, copy: usize) {
        self.0.state().connections[copy].shutdown();
    }

    /// Keeps every request for a page's control waiting (`true`), or answers them (`false`).
    pub fn hold_control(&self, held: bool) {
        self.0.state().held = held;
        self.0.changed.notify_all();
    }
}

impl HostCopy {
    /// Makes a page at `url`.
    #[must_use]
    pub fn open(&self, url: &str) -> HostView {
        let bounds = crate::Rect {
            x: 0.0,
            y: 0.0,
            width: 32.0,
            height: 16.0,
        };
        let request = ViewRequest::new(bounds, 2.0, url, &BrowserProfile::Shared);
        HostView::create(&self.live, request).unwrap_or_else(|err| panic!("create: {err}"))
    }

    /// Observes `page`.
    ///
    /// # Errors
    ///
    /// The host's refusal.
    pub fn observe(&self, page: PageId) -> Result<HostView, ReattachError> {
        HostView::observe(&self.live, INCARNATION, page)
    }
}

/// Answers one copy's messages until it disconnects.
fn serve(inner: &Inner, copy: usize, mut connection: Connection) {
    while let Ok((message, _)) = connection.recv_message::<ClientToHost>() {
        let mut state = inner.state();
        if let ClientToHost::Attach {
            role: Role::Controller,
            ..
        } = message
        {
            while state.held {
                state = inner
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        state.handle(copy, message);
    }
    let mut state = inner.state();
    for page in state.pages.values_mut() {
        page.controller.take_if(|(owner, _)| *owner == copy);
    }
}

impl State {
    fn send(&mut self, copy: usize, message: &HostToClient) {
        // A copy that went takes nothing.
        let _ = self.connections[copy].send_message(message, None);
    }

    fn reject(&mut self, copy: usize, request: RequestId, page: PageId, reason: RejectReason) {
        let rejected = HostToClient::Rejected {
            request: Some(request),
            page: Some(page),
            reason,
        };
        self.send(copy, &rejected);
    }

    fn attached(&mut self, copy: usize, request: RequestId, page: PageId, epoch: Option<u64>) {
        let url = self.pages.get(&page.0).map(|page| page.url.clone());
        let mut state = snapshot(page, 1, &url.unwrap_or_default(), "one", false);
        state.controller_epoch = epoch.map(ControllerEpoch);
        let attached = HostToClient::Attached {
            request,
            role: match epoch {
                Some(_) => Role::Controller,
                None => Role::Observer,
            },
            epoch: epoch.map(ControllerEpoch),
            snapshot: state,
            document_blob: None,
        };
        self.send(copy, &attached);
    }

    fn handle(&mut self, copy: usize, message: ClientToHost) {
        match message {
            ClientToHost::CreatePage { request, url, .. } => {
                let id = self.pages.keys().last().map_or(1, |last| last + 1);
                let page = Page {
                    url,
                    controller: Some((copy, 1)),
                    owner: copy,
                    last_epoch: 1,
                    ..Page::default()
                };
                self.pages.insert(id, page);
                self.attached(copy, request, PageId(id), Some(1));
            }
            ClientToHost::Attach {
                request,
                page,
                role,
            } => self.attach(copy, request, page, role),
            ClientToHost::ClosePage { page, epoch } => {
                if self.verdict(copy, page, epoch).is_ok()
                    && let Some(page) = self.pages.get_mut(&page.0)
                {
                    page.closed = true;
                }
            }
            ClientToHost::Navigate { page, epoch, url } => {
                if self.verdict(copy, page, epoch).is_ok()
                    && let Some(page) = self.pages.get_mut(&page.0)
                {
                    page.url.clone_from(&url);
                    page.navigations.push(url);
                }
            }
            ClientToHost::Input(input) => self.input(
                copy,
                (input.page, input.epoch, input.seq),
                input.replay_id,
                Applied::Event(input.event),
            ),
            ClientToHost::EditCommand {
                page,
                epoch,
                command,
                seq,
                replay_id,
            } => self.input(copy, (page, epoch, seq), replay_id, Applied::Edit(command)),
            ClientToHost::SealInput {
                request,
                page,
                epoch,
                through,
            } => match self.verdict(copy, page, epoch) {
                Err(reason) => self.reject(copy, request, page, reason),
                Ok(()) => {
                    if let Some(page) = self.pages.get_mut(&page.0) {
                        page.sealed = true;
                    }
                    let sealed = HostToClient::InputSealed {
                        request,
                        page,
                        epoch,
                        through,
                    };
                    self.send(copy, &sealed);
                }
            },
            ClientToHost::SetConnectionReadOnly { request, read_only } => {
                self.send(
                    copy,
                    &HostToClient::ConnectionReadOnlySet { request, read_only },
                );
            }
            ClientToHost::FinalizeHandoverReplay {
                request,
                page,
                epoch,
                handover_nonce,
            } => match self.verdict(copy, page, epoch) {
                Err(reason) => self.reject(copy, request, page, reason),
                Ok(()) => {
                    if let Some(page) = self.pages.get_mut(&page.0) {
                        page.replays
                            .retain(|replay| replay.handover_nonce != handover_nonce);
                    }
                    let done = HostToClient::HandoverReplayFinalized {
                        request,
                        page,
                        handover_nonce,
                    };
                    self.send(copy, &done);
                }
            },
            _ => {}
        }
    }

    fn attach(&mut self, copy: usize, request: RequestId, page: PageId, role: Role) {
        if self.pages.get(&page.0).is_none_or(|page| page.closed) {
            self.reject(copy, request, page, RejectReason::UnknownPage);
            return;
        }
        if role == Role::Observer {
            self.attached(copy, request, page, None);
            return;
        }
        if self.refuses.contains(&(copy, page.0)) {
            self.reject(copy, request, page, RejectReason::NotController);
            return;
        }
        let mut revoked = None;
        let mut epoch = 0;
        if let Some(page) = self.pages.get_mut(&page.0) {
            page.last_epoch += 1;
            epoch = page.last_epoch;
            revoked = page.controller.replace((copy, epoch));
            page.owner = copy;
            page.sealed = false;
            page.acked = 0;
        }
        if let Some((before, _)) = revoked.filter(|(before, _)| *before != copy) {
            let revoked = HostToClient::ControlRevoked {
                page,
                epoch: ControllerEpoch(epoch),
            };
            self.send(before, &revoked);
        }
        self.attached(copy, request, page, Some(epoch));
    }

    fn verdict(
        &self,
        copy: usize,
        page: PageId,
        epoch: ControllerEpoch,
    ) -> Result<(), RejectReason> {
        let page = self.pages.get(&page.0).filter(|page| !page.closed);
        let page = page.ok_or(RejectReason::UnknownPage)?;
        match page.controller {
            Some((owner, current)) if owner == copy && current == epoch.0 => Ok(()),
            Some((owner, _)) if owner == copy => Err(RejectReason::StaleEpoch),
            _ => Err(RejectReason::NotController),
        }
    }

    fn input(
        &mut self,
        copy: usize,
        (page, epoch, seq): (PageId, ControllerEpoch, InputSeq),
        replay: Option<ReplayId>,
        input: Applied,
    ) {
        let sealed = self.pages.get(&page.0).is_some_and(|page| page.sealed);
        let refusal = match self.verdict(copy, page, epoch) {
            Ok(()) if sealed => Some(RejectReason::InputSealed),
            Ok(()) => None,
            Err(reason) => Some(reason),
        };
        if let Some(reason) = refusal {
            let rejected = HostToClient::InputRejected {
                page,
                epoch,
                seq,
                reason,
                detail: String::new(),
            };
            self.send(copy, &rejected);
            return;
        }
        if let Some(page) = self.pages.get_mut(&page.0) {
            page.acked = seq.0;
            if replay.is_none_or(|replay| page.replays.insert(replay)) {
                page.applied.push(input);
            }
        }
        self.send(copy, &HostToClient::InputAck { page, seq });
    }
}
