//! A scripted CEF host on a real socket in this process, for tests that need a real
//! [`HostView`] without Chromium. A failed step panics: it is an assertion of the test.

use super::{HostView, Live, ProcessIncarnation, Router, ViewRequest};
use crate::BrowserProfile;
use crate::ipc::{Connection, IpcServer, PeerRequirement};
use crate::proxy::HostProxy;
use conn_web_proto::{
    ClientToHost, CloseReason, ConsoleLevel, ControllerEpoch, DocumentCommitted, DocumentId, Hello,
    HostToClient, JsOutcome, LoadEvent, LoadingState, PageId, PageSnapshot, RequestId, Role,
    ToolbarResponse,
};
use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::time::Duration;

const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const STEP: Duration = Duration::from_secs(10);

pub(super) const INCARNATION: ProcessIncarnation = ProcessIncarnation {
    pid: 4242,
    start_time_us: 1_000,
};

fn must<T, E: Display>(result: Result<T, E>, what: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{what}: {err}"),
    }
}

pub(super) fn hello() -> Hello {
    Hello::new(ARCHIVE, "dev")
}

pub(super) struct Fixture {
    _root: tempfile::TempDir,
    _server: IpcServer,
    pub(super) host: Connection,
    pub(super) live: Arc<Live>,
}

pub(super) fn fixture(generation: u64) -> Fixture {
    let root = must(tempfile::tempdir(), "tempdir");
    let dir = root.path().join("ns");
    let server = must(IpcServer::bind(&dir, PeerRequirement::SameUser), "bind");
    let (host, proxy) = std::thread::scope(|scope| {
        let accept = scope.spawn(|| {
            let mut host = must(server.accept(), "accept");
            must(host.handshake(&hello()), "host handshake");
            host
        });
        let proxy = must(
            HostProxy::connect(&dir, &PeerRequirement::SameUser, &hello()),
            "connect",
        );
        let Ok(host) = accept.join() else {
            panic!("the accept thread panicked");
        };
        (host, proxy)
    });
    must(host.set_read_timeout(Some(STEP)), "timeout");
    let live = Arc::new(Live {
        generation,
        incarnation: Some(INCARNATION),
        proxy,
        session: None,
        router: Arc::new(Router::default()),
        stopped: AtomicBool::new(false),
        read_only: AtomicBool::new(false),
    });
    Fixture {
        _root: root,
        _server: server,
        host,
        live,
    }
}

pub(super) fn snapshot(
    page: PageId,
    revision: u64,
    url: &str,
    title: &str,
    locked: bool,
) -> PageSnapshot {
    PageSnapshot {
        page,
        revision,
        nav_seq: 1,
        document: Some(DocumentId(1)),
        url: url.into(),
        origin: Some("https://site.test".into()),
        title: title.into(),
        loading: LoadingState::Idle,
        can_go_back: false,
        can_go_forward: false,
        controller_epoch: Some(ControllerEpoch(1)),
        frame: None,
        devtools_open: false,
        devtools: None,
        devtools_parent: None,
        credential_locked: locked,
    }
}

#[cfg(test)]
pub(super) fn recv(host: &mut Connection) -> ClientToHost {
    must(host.recv_message::<ClientToHost>(), "host recv").0
}

pub(super) fn push(host: &mut Connection, message: &HostToClient) {
    must(host.send_message(message, None), "push");
}

/// Makes a view of page `page` while the host answers as controller with epoch 1.
#[cfg(test)]
pub(super) fn create(fx: &mut Fixture, page: PageId) -> HostView {
    create_from(fx, page, recv)
}

/// [`create`], taking what the view sends from `next`.
fn create_from(
    fx: &mut Fixture,
    page: PageId,
    next: impl Fn(&mut Connection) -> ClientToHost,
) -> HostView {
    std::thread::scope(|scope| {
        let live = &fx.live;
        let pending = scope.spawn(move || {
            HostView::create(
                live,
                ViewRequest::new(
                    crate::Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 32.0,
                        height: 16.0,
                    },
                    2.0,
                    "https://site.test/",
                    &BrowserProfile::Shared,
                ),
            )
        });
        // A view made before this one may still be sending.
        let request = loop {
            if let ClientToHost::CreatePage { request, .. } = next(&mut fx.host) {
                break request;
            }
        };
        push(
            &mut fx.host,
            &HostToClient::Attached {
                request,
                role: Role::Controller,
                epoch: Some(ControllerEpoch(1)),
                snapshot: snapshot(page, 1, "https://site.test/", "one", false),
                document_blob: None,
            },
        );
        let Ok(view) = pending.join() else {
            panic!("the create thread panicked");
        };
        must(view, "create")
    })
}

/// One script a view sent, as the host got it.
#[derive(Debug)]
pub struct SentScript {
    request: RequestId,
    /// The document it may run in.
    pub document: DocumentId,
    /// Its source.
    pub source: String,
    /// The origin it may run in.
    pub origin: String,
}

/// A host whose pages do what a test says. Every step acts on the page opened last, and is
/// routed to its view before the call returns.
pub struct ScriptedHost {
    fx: Fixture,
    /// What the views sent, read on a thread of its own as the real host does: a view's thread
    /// holds the connection until a large script is read.
    sent: Receiver<ClientToHost>,
    page: PageId,
    document: u64,
    revision: u64,
}

impl std::fmt::Debug for ScriptedHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedHost")
            .field("page", &self.page)
            .finish_non_exhaustive()
    }
}

impl Default for ScriptedHost {
    fn default() -> Self {
        let fx = fixture(1);
        must(fx.host.set_read_timeout(None), "timeout");
        let mut host = must(fx.host.try_clone(), "clone");
        let (tx, sent) = std::sync::mpsc::channel();
        // Ends when the views' side of the connection closes.
        std::thread::spawn(move || {
            while let Ok((message, _)) = host.recv_message::<ClientToHost>() {
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            fx,
            sent,
            page: PageId(0),
            document: 1,
            revision: 1,
        }
    }
}

impl ScriptedHost {
    /// Opens the next page, on a document of another origin than any test page's.
    pub fn open(&mut self) -> HostView {
        self.page = PageId(self.page.0 + 1);
        let sent = &self.sent;
        create_from(&mut self.fx, self.page, |_| {
            must(sent.recv_timeout(STEP), "host recv")
        })
    }

    fn event(&mut self, event: &HostToClient) {
        push(&mut self.fx.host, event);
        let event = must(self.fx.live.proxy.next_event(STEP), "route");
        self.fx.live.router.route(event);
    }

    /// The document committed last.
    #[must_use]
    pub fn document(&self) -> DocumentId {
        DocumentId(self.document)
    }

    /// The document at `url`, of `origin`, commits.
    pub fn commit(&mut self, url: &str, origin: &str) {
        self.document += 1;
        let commit = DocumentCommitted {
            page: self.page,
            document: DocumentId(self.document),
            url: url.to_owned(),
            origin: origin.to_owned(),
        };
        self.event(&HostToClient::DocumentCommitted(commit));
    }

    /// The main frame's load of `url` starts and ends with HTTP `status`.
    pub fn load(&mut self, url: &str, status: i32) {
        self.start_load(url);
        self.end_load(url, status);
    }

    /// The main frame starts on `url`.
    pub fn start_load(&mut self, url: &str) {
        self.event(&HostToClient::Load(LoadEvent::Start {
            page: self.page,
            url: url.to_owned(),
        }));
    }

    /// The main frame's load of `url` ends with HTTP `status`.
    pub fn end_load(&mut self, url: &str, status: i32) {
        self.event(&HostToClient::Load(LoadEvent::End {
            page: self.page,
            url: url.to_owned(),
            status,
        }));
    }

    /// The main frame's document at `url` answers, with this `x-toolbar` header or none.
    pub fn respond(&mut self, url: &str, toolbar: Option<&str>) {
        self.event(&HostToClient::ToolbarResponse(ToolbarResponse {
            page: self.page,
            document: true,
            method: "GET".to_owned(),
            url: url.to_owned(),
            full: toolbar.map(ToOwned::to_owned),
            summary: None,
        }));
    }

    /// The page writes `message` to its console.
    pub fn console(&mut self, message: &str) {
        self.event(&HostToClient::Console {
            page: self.page,
            document: self.document(),
            level: ConsoleLevel::Debug,
            message: Some(message.to_owned()),
        });
    }

    /// The load of `url` in the main frame, or in a frame inside it, is refused.
    pub fn refuse_load(&mut self, url: &str, frame: LoadFrame) {
        self.event(&HostToClient::Load(LoadEvent::Error {
            page: self.page,
            url: url.to_owned(),
            code: -102,
            text: "ERR_CONNECTION_REFUSED".to_owned(),
            main_frame: frame == LoadFrame::Main,
        }));
    }

    /// The page's process crashes.
    pub fn crash(&mut self) {
        self.event(&HostToClient::PageClosed {
            page: self.page,
            reason: CloseReason::Crashed,
        });
    }

    /// The page's snapshot says from now on that it is at `url`.
    pub fn show(&mut self, url: &str) {
        self.revision += 1;
        let shown = snapshot(self.page, self.revision, url, "one", false);
        push(&mut self.fx.host, &HostToClient::Snapshot(shown));
        // A snapshot is no event. The next event comes after it.
        self.console("");
    }

    /// The next load a view asks for.
    pub fn next_navigation(&mut self) -> SentNavigation {
        loop {
            match must(self.sent.recv_timeout(STEP), "host recv") {
                ClientToHost::Navigate { url, .. } => return SentNavigation::To(url),
                ClientToHost::History { delta: 0, .. } => return SentNavigation::Reload,
                _ => {}
            }
        }
    }

    /// Everything the views sent up to their next script, which is left out.
    pub fn sent_before_next_script(&mut self) -> Vec<ClientToHost> {
        let mut sent = Vec::new();
        loop {
            match must(self.sent.recv_timeout(STEP), "host recv") {
                ClientToHost::ExecuteJs(_) => return sent,
                message => sent.push(message),
            }
        }
    }

    /// The next script a view sends.
    pub fn next_script(&mut self) -> SentScript {
        loop {
            if let ClientToHost::ExecuteJs(js) = must(self.sent.recv_timeout(STEP), "host recv") {
                return SentScript {
                    request: js.request,
                    document: js.document,
                    source: js.source,
                    origin: js.expected_origin,
                };
            }
        }
    }

    /// `script` ran to its end, or threw `exception`.
    ///
    /// A script for another document than the one committed last does not run, as in Chromium.
    pub fn answer(&mut self, script: &SentScript, exception: Option<&str>) {
        let outcome = exception.map_or_else(
            || JsOutcome::Value {
                json: "null".to_owned(),
            },
            |message| JsOutcome::Exception {
                message: message.to_owned(),
            },
        );
        let outcome = if script.document == self.document() {
            outcome
        } else {
            JsOutcome::DocumentChanged {
                current: Some(self.document()),
            }
        };
        push(
            &mut self.fx.host,
            &HostToClient::JsResult {
                request: script.request,
                outcome,
            },
        );
    }
}

/// A load a view asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SentNavigation {
    /// Going to an address, which starts no document when only its `#` part is new.
    To(String),
    /// Loading the shown document again.
    Reload,
}

/// Which frame of a page a load belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadFrame {
    /// The page's own document.
    Main,
    /// A frame inside it.
    Child,
}
