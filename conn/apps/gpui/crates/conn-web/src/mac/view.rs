//! Offscreen-rendered (OSR) CEF browser view on macOS.
//!
//! Renders pages into an in-memory 32-bit BGRA frame buffer at the display's
//! device scale factor and forwards mouse, wheel, keyboard, and focus events
//! explicitly from GPUI.

#![expect(
    clippy::too_many_arguments,
    reason = "cef-rs `wrap_client!` generates a constructor with one argument per handler"
)]

use super::address::{CommittedDocument, MainFrameAddress};
use crate::cdp::{CdpCore, CdpHandle, DialogChangeListener, FileChooserInfo, JsDialogInfo, UiTask};
use crate::context_menu::{self, ContextCommand, Entry, LinkTarget, MenuParams};
use crate::frame::FrameStore;
use crate::load_error::{self, LoadError};
use crate::menu::{
    self, Answer, ContextMenuEvent, ContextMenuReply, ContextMenuRequest, RawKind, RawMenuItem,
};
use crate::{
    CursorKind, EditCommand, FrameSnapshot, KeyEvent, KeyEventKind, Modifiers, MouseButton, Rect,
    WebError, WebRuntimeState,
};
use cef::*;
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char};
use std::fmt;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

type FrameCallback = Arc<dyn Fn() + Send + Sync>;
type LoadEndCallback = Arc<dyn Fn(&str, i32) + Send + Sync>;
type LoadStartCallback = Arc<dyn Fn(&str) + Send + Sync>;
type LoadErrorCallback = Arc<dyn Fn(&LoadError, bool) + Send + Sync>;
type DocumentStartCallback = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
type ConsoleMessageCallback = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// The page's address and its icon as PNG bytes.
type FaviconCallback = Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>;
/// A committed main-frame document: its generation and URL.
type DocumentCommitCallback = Arc<dyn Fn(u64, &str) + Send + Sync>;
/// The icon of a committed document: its generation, its URL and the icon as PNG bytes.
type DocumentFaviconCallback = Arc<dyn Fn(u64, &str, Vec<u8>) + Send + Sync>;
type ContextMenuCallback = Arc<dyn Fn(ContextMenuEvent) + Send + Sync>;
type OpenTabCallback = Arc<dyn Fn(crate::NewTabRequest) + Send + Sync>;
/// The host's new-tab handler, shared by the popup and request handlers.
pub(crate) type OpenTabSlot = Arc<Mutex<Option<OpenTabCallback>>>;
/// The origin a view's main frame is held to, shared with the request handler.
pub(crate) type NavigationOriginSlot = Arc<Mutex<Option<String>>>;
/// Where a host page's renderer messages, crash and console go (`crate::host_page`); empty for
/// every other view.
pub(crate) type HostSignalSlot = Arc<Mutex<Option<crate::host_page::HostSignalSink>>>;
/// The network policy a view was made with (a web panel's); fixed for the view's life.
pub(crate) type SharedRequestPolicy = Option<Arc<dyn crate::RequestPolicy>>;

/// Ref-counted CEF `Browser` handle marshaled onto `ThreadId::UI` for CDP dispatch.
struct SendBrowser(Browser);

// SAFETY: CEF's `cef_browser_t` uses atomic reference counting (`AddRef`/`Release`), and every
// method call on `self.0` is guarded to execute exclusively on `ThreadId::UI` via `post_task`.
unsafe impl Send for SendBrowser {}
// SAFETY: The shared handle only accesses the browser on `ThreadId::UI`.
unsafe impl Sync for SendBrowser {}

impl SendBrowser {
    /// Hands a DevTools companion's frontend one CDP envelope through its renderer, only while
    /// its main frame is the bundled frontend. Must run on `ThreadId::UI`.
    fn send_frontend(&self, text: &str) -> bool {
        let Some(frame) = self.0.main_frame() else {
            return false;
        };
        if !crate::host_page::is_devtools_frontend_url(&CefString::from(&frame.url()).to_string()) {
            return false;
        }
        let Some(mut message) = process_message_create(Some(&CefString::from(
            crate::host_page::DEVTOOLS_MESSAGE_NAME,
        ))) else {
            return false;
        };
        let Some(args) = message.argument_list() else {
            return false;
        };
        args.set_string(0, Some(&CefString::from(text)));
        frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
        true
    }

    fn send_cdp(&self, bytes: &[u8]) -> Result<(), &'static str> {
        let host = self
            .0
            .host()
            .ok_or("CEF browser host is unavailable for CDP.")?;
        if host.send_dev_tools_message(Some(bytes)) == 0 {
            return Err("CEF rejected the DevTools message.");
        }
        Ok(())
    }
}

/// CEF `JsdialogCallback` wrapper answered exclusively on `ThreadId::UI`.
struct SendJsDialogCallback(JsdialogCallback);

// SAFETY: CEF callbacks use atomic refcounting and `cont` is always invoked on `ThreadId::UI`.
unsafe impl Send for SendJsDialogCallback {}

/// CEF `FileDialogCallback` wrapper answered exclusively on `ThreadId::UI`.
struct SendFileDialogCallback(FileDialogCallback);

// SAFETY: CEF callbacks use atomic refcounting and `cont`/`cancel` are invoked on `ThreadId::UI`.
unsafe impl Send for SendFileDialogCallback {}

/// CEF `BeforeDownloadCallback` wrapper, executed or dropped exclusively on `ThreadId::UI`.
struct SendBeforeDownloadCallback(BeforeDownloadCallback);

// SAFETY: CEF callbacks use atomic refcounting and `cont` is always invoked on `ThreadId::UI`;
// dropping it there unexecuted cancels the download (`cef_download_handler.h`).
unsafe impl Send for SendBeforeDownloadCallback {}

struct PendingJsDialog {
    info: JsDialogInfo,
    callback: SendJsDialogCallback,
}

/// A host page's picker, held until the host answers it (`crate::host_page`).
enum HostPicker {
    /// A file picker: `cont` with the paths, or `cancel`.
    File(SendFileDialogCallback),
    /// A download's save destination: `cont(path, 0)`, or dropped unexecuted to cancel.
    Download(SendBeforeDownloadCallback),
}

/// Ids of host pages' dialogs and pickers, unique within the process.
static NEXT_HOST_UI_ID: AtomicU64 = AtomicU64::new(1);

fn next_host_ui_id() -> u64 {
    NEXT_HOST_UI_ID.fetch_add(1, Ordering::Relaxed)
}

struct PendingFileChooser {
    info: FileChooserInfo,
    callback: SendFileDialogCallback,
}

wrap_task! {
    struct UiClosureTask {
        func: Arc<Mutex<Option<UiTask>>>,
    }

    impl Task {
        fn execute(&self) {
            let func = self.func.lock().ok().and_then(|mut slot| slot.take());
            if let Some(func) = func {
                func();
            }
        }
    }
}

fn run_on_ui_thread(func: UiTask) -> bool {
    if currently_on(ThreadId::UI) == 1 {
        func();
        true
    } else {
        let mut task = UiClosureTask::new(Arc::new(Mutex::new(Some(func))));
        post_task(ThreadId::UI, Some(&mut task)) != 0
    }
}

struct Shared {
    size: Mutex<(i32, i32)>,
    scale: Mutex<f32>,
    frame: Mutex<FrameStore>,
    frame_generation: AtomicU64,
    /// Bumped when the title, address, loading or history state or load error changes.
    page_state_generation: AtomicU64,
    cursor: AtomicU8,
    /// The shown address and the committed document (`super::address`).
    address: MainFrameAddress,
    title: Mutex<String>,
    can_go_back: AtomicBool,
    can_go_forward: AtomicBool,
    load_count: AtomicU32,
    on_frame: Mutex<Option<FrameCallback>>,
    on_load_end: Mutex<Option<LoadEndCallback>>,
    on_load_start: Mutex<Option<LoadStartCallback>>,
    /// A navigation of any frame failed, before or after it committed: `(error, main_frame)`.
    on_load_error: Mutex<Option<LoadErrorCallback>>,
    /// The main frame's address changed: a load, or a same-document `pushState` or hash change.
    on_address_change: Mutex<Option<LoadStartCallback>>,
    /// Makes the script that runs in each new main-frame document at once (`on_document_start`).
    on_document_start: Mutex<Option<DocumentStartCallback>>,
    /// The Laravel Toolbar's response headers (`toolbar_hooks`); shared with the request handler.
    toolbar_response: super::toolbar_hooks::ToolbarResponseSlot,
    on_console_message: Mutex<Option<ConsoleMessageCallback>>,
    on_favicon: Mutex<Option<FaviconCallback>>,
    /// [`Self::on_favicon`] with the generation of the document that declared the icon.
    on_document_favicon: Mutex<Option<DocumentFaviconCallback>>,
    /// A new main-frame document committed.
    on_document_commit: Mutex<Option<DocumentCommitCallback>>,
    /// [`Self::on_address_change`] with the generation of the committed document it was shown in.
    on_document_address_change: Mutex<Option<DocumentCommitCallback>>,
    on_context_menu: Mutex<Option<ContextMenuCallback>>,
    on_open_tab: OpenTabSlot,
    /// The only origin the main frame may load, for a view held to one (a web panel).
    navigation_origin: NavigationOriginSlot,
    /// What the page may load at all, for a view made with a policy (a web panel).
    request_policy: SharedRequestPolicy,
    /// When the last `load_url` was called, and how many paints came since (trace only).
    load_began: Mutex<Option<std::time::Instant>>,
    paints_since_load: AtomicU32,
    /// Why the last main-frame load failed, until the next load starts.
    load_error: Mutex<Option<LoadError>>,
    /// Whether JS dialogs (`alert`/`confirm`/`prompt`/`beforeunload`) are intercepted for agents.
    intercept_dialogs: AtomicBool,
    pending_js_dialog: Mutex<Option<PendingJsDialog>>,
    /// Whether file choosers (`<input type="file">`) are intercepted for agent uploads.
    intercept_file_dialogs: AtomicBool,
    pending_file_chooser: Mutex<Option<PendingFileChooser>>,
    on_dialog_change: Mutex<Option<DialogChangeListener>>,
    /// A hidden view that keeps running drops its paints here instead of storing them.
    paint_suppressed: AtomicBool,
    /// A host page's signal sink (`crate::host_page`); `None` for every other view.
    host_signals: HostSignalSlot,
    /// A host page (`crate::host_page`): its dialogs, pickers and downloads never open native
    /// UI; they reach the host as [`crate::host_page::HostSignal`]s and wait for its answer.
    host_mode: bool,
    /// A host page's open dialogs, by id.
    host_dialogs: Mutex<std::collections::BTreeMap<u64, SendJsDialogCallback>>,
    /// A host page's open pickers and pending downloads, by id.
    host_pickers: Mutex<std::collections::BTreeMap<u64, HostPicker>>,
    /// A host page's open right-click menus, by id; each answers CEF exactly once.
    host_menus: Mutex<std::collections::BTreeMap<u64, ContextMenuReply>>,
    /// A DevTools companion (`crate::host_page::EXTRA_DEVTOOLS_FRONTEND`): its frontend's protocol
    /// messages go to the bridge here (`crate::devtools`).
    devtools_frontend: bool,
    devtools_inbound: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
}

impl Shared {
    fn host_signal(&self, signal: crate::host_page::HostSignal) {
        let sink = self.host_signals.lock().ok().and_then(|slot| slot.clone());
        if let Some(sink) = sink {
            sink(signal);
        }
    }

    /// Holds a host page's dialog and reports it to the host.
    fn hold_host_dialog(&self, kind: conn_web_proto::DialogKind, callback: &JsdialogCallback) {
        let id = next_host_ui_id();
        // The kind only: a dialog's text is the page's and may hold a credential.
        let label = match &kind {
            conn_web_proto::DialogKind::Alert { .. } => "alert",
            conn_web_proto::DialogKind::Confirm { .. } => "confirm",
            conn_web_proto::DialogKind::Prompt { .. } => "prompt",
            conn_web_proto::DialogKind::BeforeUnload { .. } => "beforeunload",
        };
        trace(&format!("host dialog #{id} held: {label}"));
        if let Ok(mut dialogs) = self.host_dialogs.lock() {
            dialogs.insert(id, SendJsDialogCallback(callback.clone()));
        }
        self.host_signal(crate::host_page::HostSignal::Dialog { id, kind });
        self.notify_frame();
    }

    /// Holds a host page's picker or download and reports it to the host.
    fn hold_host_picker(
        &self,
        picker: HostPicker,
        mode: conn_web_proto::PickerMode,
        accept_types: Vec<String>,
        default_name: Option<String>,
    ) {
        let id = next_host_ui_id();
        trace(&format!("host picker #{id} held: {mode:?}"));
        if let Ok(mut pickers) = self.host_pickers.lock() {
            pickers.insert(id, picker);
        }
        self.host_signal(crate::host_page::HostSignal::Picker {
            id,
            mode,
            accept_types,
            default_name,
        });
        self.notify_frame();
    }

    fn notify_dialog_change(&self) {
        let cb = self
            .on_dialog_change
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(callback) = cb {
            callback();
        }
    }
    /// Notes the start of a load, for the timings `CONN_WEB_TRACE=1` prints.
    fn mark_load_began(&self) {
        if let Ok(mut began) = self.load_began.lock() {
            *began = Some(std::time::Instant::now());
        }
        self.paints_since_load.store(0, Ordering::Release);
    }

    /// `"+123ms"` since the last `load_url`, or `"+?"` when none was made.
    fn since_load(&self) -> String {
        self.load_began
            .lock()
            .ok()
            .and_then(|began| *began)
            .map_or_else(
                || "+?".to_owned(),
                |t| format!("+{}ms", t.elapsed().as_millis()),
            )
    }

    fn notify_frame(&self) {
        let cb = self.on_frame.lock().ok().and_then(|slot| slot.clone());
        if let Some(callback) = cb {
            callback();
        }
    }

    /// A page fact the host shows changed: count it, then wake the host like a frame does.
    fn notify_page_state(&self) {
        self.page_state_generation.fetch_add(1, Ordering::AcqRel);
        self.notify_frame();
    }
}

/// What kind of host browser a view is.
enum Hosted<'a> {
    /// A host page, with its arm file.
    Page(&'a std::path::Path),
    /// A host page's DevTools companion.
    DevTools,
}

/// Handle to an offscreen-rendered CEF browser view.
pub(crate) struct MacBrowserView {
    browser: Browser,
    size: Cell<(i32, i32)>,
    scale: Cell<f32>,
    hidden: Cell<bool>,
    /// How this view hides: suspended (an ordinary hidden tab) or kept running (a web panel).
    hidden_mode: Cell<crate::HiddenMode>,
    /// The paint rate the host asked for, restored when a kept-running view shows again.
    frame_rate: Cell<i32>,
    closed: Cell<bool>,
    shared: Arc<Shared>,
    cdp_core: Arc<Mutex<CdpCore>>,
    cdp_handle: CdpHandle,
    cdp_registration: RefCell<Option<Registration>>,
}

/// A cloneable, thread-safe handle on one page's automation channel. Dialog and file-picker
/// answers hop to CEF's UI thread themselves.
#[derive(Clone)]
pub(crate) struct MacPageControl {
    shared: Arc<Shared>,
    cdp: CdpHandle,
}

impl MacPageControl {
    pub(crate) fn cdp(&self) -> CdpHandle {
        self.cdp.clone()
    }

    pub(crate) fn set_intercept_dialogs(&self, intercept: bool) {
        self.shared
            .intercept_dialogs
            .store(intercept, Ordering::Release);
    }

    pub(crate) fn pending_js_dialog(&self) -> Option<JsDialogInfo> {
        self.shared
            .pending_js_dialog
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|d| d.info.clone()))
    }

    pub(crate) fn handle_js_dialog(&self, accept: bool, prompt_text: Option<&str>) -> bool {
        let pending = self
            .shared
            .pending_js_dialog
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let Some(pending) = pending else {
            return false;
        };
        let text = prompt_text.map(str::to_owned);
        run_on_ui_thread(Box::new(move || {
            let input = text.as_deref().map(CefString::from);
            pending.callback.0.cont(i32::from(accept), input.as_ref());
        }));
        self.shared.notify_dialog_change();
        true
    }

    pub(crate) fn set_intercept_file_dialogs(&self, intercept: bool) {
        self.shared
            .intercept_file_dialogs
            .store(intercept, Ordering::Release);
    }

    pub(crate) fn pending_file_chooser(&self) -> Option<FileChooserInfo> {
        self.shared
            .pending_file_chooser
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|c| c.info.clone()))
    }

    pub(crate) fn resolve_file_chooser(&self, paths: &[String]) -> bool {
        let pending = self
            .shared
            .pending_file_chooser
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let Some(pending) = pending else {
            return false;
        };
        let owned_paths = paths.to_vec();
        run_on_ui_thread(Box::new(move || {
            if owned_paths.is_empty() {
                pending.callback.0.cancel();
            } else {
                let mut list = CefStringList::new();
                for path in &owned_paths {
                    list.append(path);
                }
                pending.callback.0.cont(Some(&mut list));
            }
        }));
        self.shared.notify_dialog_change();
        true
    }

    pub(crate) fn on_dialog_change(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_dialog_change.lock() {
            *slot = Some(Arc::new(callback));
        }
    }
}

impl fmt::Debug for MacBrowserView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacBrowserView")
            .field("url", &self.url())
            .field("title", &self.title())
            .field("size", &self.size.get())
            .field("scale", &self.scale.get())
            .field("hidden", &self.hidden.get())
            .field("closed", &self.closed.get())
            .field("frame_generation", &self.frame_generation())
            .finish()
    }
}

impl MacBrowserView {
    pub(crate) fn create(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &crate::BrowserProfile,
        policy: SharedRequestPolicy,
    ) -> Result<Self, WebError> {
        Self::create_inner(bounds, scale, url, profile, policy, None)
    }

    /// A host page's view (`crate::host_page`): its renderer is told its arm file through the
    /// browser's `extra_info`, and its renderer messages, crash and console reach `signals`.
    pub(crate) fn create_hosted(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &crate::BrowserProfile,
        policy: SharedRequestPolicy,
        arm: &std::path::Path,
        signals: crate::host_page::HostSignalSink,
    ) -> Result<Self, WebError> {
        Self::create_inner(
            bounds,
            scale,
            url,
            profile,
            policy,
            Some((Hosted::Page(arm), signals)),
        )
    }

    /// A host page's DevTools companion: an offscreen browser on the bundled frontend whose
    /// protocol traffic is carried by `crate::devtools::DevToolsBridge` to `inspected`. It is a
    /// host page in every other respect (its dialogs, pickers, menus and console reach
    /// `signals`), but it binds no documents.
    pub(crate) fn create_devtools_frontend(
        bounds: Rect,
        scale: f32,
        profile: &crate::BrowserProfile,
        inspected: &Self,
        signals: crate::host_page::HostSignalSink,
    ) -> Result<(Self, crate::devtools::DevToolsBridge), WebError> {
        let inspected_cdp = inspected.cdp().ok_or(WebError::NotRunning)?;
        let view = Self::create_inner(
            bounds,
            scale,
            crate::host_page::DEVTOOLS_FRONTEND_URL,
            profile,
            None,
            Some((Hosted::DevTools, signals)),
        )?;
        let companion = Arc::new(SendBrowser(view.browser.clone()));
        let bridge = crate::devtools::DevToolsBridge::new(
            inspected_cdp,
            Box::new(move |text: String| {
                let companion = companion.clone();
                if currently_on(ThreadId::UI) == 1 {
                    companion.send_frontend(&text)
                } else {
                    run_on_ui_thread(Box::new(move || {
                        companion.send_frontend(&text);
                    }))
                }
            }),
        );
        if let Ok(mut slot) = view.shared.devtools_inbound.lock() {
            *slot = Some(bridge.inbound());
        }
        Ok((view, bridge))
    }

    fn create_inner(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &crate::BrowserProfile,
        policy: SharedRequestPolicy,
        hosted: Option<(Hosted<'_>, crate::host_page::HostSignalSink)>,
    ) -> Result<Self, WebError> {
        if super::host::state() != WebRuntimeState::Running {
            return Err(WebError::NotRunning);
        }
        // First, so a profile that cannot be opened opens no view at all.
        let mut context = super::profile::request_context(profile)?;
        // The page's service and shared workers send requests with no browser; in a panel's own
        // profile they are held to the page's worker policy (by default, the page's own).
        if let Some(policy) = &policy {
            let workers = policy.worker_policy().unwrap_or_else(|| policy.clone());
            super::profile::hold_workers_to(profile, workers);
        }

        let width = (bounds.width.max(1.0).round() as i32).max(1);
        let height = (bounds.height.max(1.0).round() as i32).max(1);
        let scale = if scale.is_finite() && scale >= 1.0 {
            scale
        } else {
            1.0
        };
        let host_mode = hosted.is_some();
        let devtools_frontend = matches!(hosted, Some((Hosted::DevTools, _)));

        let shared = Arc::new(Shared {
            size: Mutex::new((width, height)),
            scale: Mutex::new(scale),
            frame: Mutex::new(FrameStore::default()),
            frame_generation: AtomicU64::new(0),
            paint_suppressed: AtomicBool::new(false),
            page_state_generation: AtomicU64::new(0),
            cursor: AtomicU8::new(cursor_to_u8(CursorKind::Default)),
            address: MainFrameAddress::new(url),
            title: Mutex::new(String::new()),
            can_go_back: AtomicBool::new(false),
            can_go_forward: AtomicBool::new(false),
            load_count: AtomicU32::new(0),
            on_frame: Mutex::new(None),
            on_load_end: Mutex::new(None),
            on_load_start: Mutex::new(None),
            on_load_error: Mutex::new(None),
            on_address_change: Mutex::new(None),
            on_document_start: Mutex::new(None),
            toolbar_response: Arc::new(Mutex::new(None)),
            on_console_message: Mutex::new(None),
            on_favicon: Mutex::new(None),
            on_document_favicon: Mutex::new(None),
            on_document_commit: Mutex::new(None),
            on_document_address_change: Mutex::new(None),
            on_context_menu: Mutex::new(None),
            on_open_tab: Arc::new(Mutex::new(None)),
            navigation_origin: Arc::new(Mutex::new(None)),
            request_policy: policy.clone(),
            load_began: Mutex::new(None),
            paints_since_load: AtomicU32::new(0),
            load_error: Mutex::new(None),
            // A host page intercepts its dialogs and pickers from before its first navigation.
            intercept_dialogs: AtomicBool::new(host_mode),
            pending_js_dialog: Mutex::new(None),
            intercept_file_dialogs: AtomicBool::new(host_mode),
            pending_file_chooser: Mutex::new(None),
            on_dialog_change: Mutex::new(None),
            host_signals: Arc::new(Mutex::new(None)),
            host_mode,
            host_dialogs: Mutex::new(std::collections::BTreeMap::new()),
            host_pickers: Mutex::new(std::collections::BTreeMap::new()),
            host_menus: Mutex::new(std::collections::BTreeMap::new()),
            devtools_frontend,
            devtools_inbound: Mutex::new(None),
        });
        let mut extra_info = None;
        if let Some((kind, signals)) = hosted {
            let dict = dictionary_value_create().ok_or_else(|| {
                WebError::Runtime("CEF could not allocate a host page's extra_info".into())
            })?;
            match kind {
                Hosted::Page(arm) => {
                    // A policy page's documents without a response get its policy from the
                    // renderer (`host_page::inert_csp_source`).
                    if let Some(policy) = policy.as_deref() {
                        dict.set_string(
                            Some(&CefString::from(crate::host_page::EXTRA_INERT_CSP)),
                            Some(&CefString::from(
                                crate::host_page::document_csp(policy).as_str(),
                            )),
                        );
                    }
                    dict.set_string(
                        Some(&CefString::from(crate::host_page::EXTRA_ARM_PATH)),
                        Some(&CefString::from(arm.to_string_lossy().as_ref())),
                    )
                }
                Hosted::DevTools => dict.set_bool(
                    Some(&CefString::from(crate::host_page::EXTRA_DEVTOOLS_FRONTEND)),
                    1,
                ),
            };
            extra_info = Some(dict);
            if let Ok(mut slot) = shared.host_signals.lock() {
                *slot = Some(signals);
            }
        }

        let window_info = WindowInfo {
            runtime_style: RuntimeStyle::ALLOY,
            ..WindowInfo::default()
        }
        .set_as_windowless(std::ptr::null_mut());

        let settings = BrowserSettings {
            windowless_frame_rate: crate::DEFAULT_FRAME_RATE,
            javascript_access_clipboard: State::DISABLED,
            ..Default::default()
        };

        let mut client = ViewClient::new(
            ViewRenderHandler::new(shared.clone()),
            ViewLifeSpan::new(shared.clone()),
            ViewLoadHandler::new(shared.clone()),
            ViewDisplayHandler::new(shared.clone()),
            ViewContextMenu::new(shared.clone()),
            ViewDownloadHandler::new(shared.clone()),
            super::toolbar_hooks::ToolbarRequestHandler::new(
                shared.toolbar_response.clone(),
                shared.on_open_tab.clone(),
                shared.navigation_origin.clone(),
                policy,
                shared.host_signals.clone(),
            ),
            ViewJsDialogHandler::new(shared.clone()),
            ViewDialogHandler::new(shared.clone()),
            shared.clone(),
        );

        let browser = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&CefString::from(url)),
            Some(&settings),
            extra_info.as_mut(),
            Some(&mut context),
        )
        .ok_or_else(|| WebError::Runtime("CEF failed to create offscreen browser view".into()))?;

        let host = browser
            .host()
            .ok_or_else(|| WebError::Runtime("created CEF browser has no host".into()))?;
        host.notify_screen_info_changed();
        host.was_resized();

        let cdp_core = Arc::new(Mutex::new(CdpCore::default()));
        let mut observer = ViewDevToolsObserver::new(cdp_core.clone());
        let cdp_registration = host.add_dev_tools_message_observer(Some(&mut observer));
        let send_browser = SendBrowser(browser.clone());
        let cdp_handle = CdpHandle::new(
            cdp_core.clone(),
            run_on_ui_thread,
            Arc::new(move |bytes| send_browser.send_cdp(bytes)),
        );

        Ok(Self {
            browser,
            size: Cell::new((width, height)),
            scale: Cell::new(scale),
            hidden: Cell::new(false),
            hidden_mode: Cell::new(crate::HiddenMode::Suspend),
            frame_rate: Cell::new(crate::DEFAULT_FRAME_RATE),
            closed: Cell::new(false),
            shared,
            cdp_core,
            cdp_handle,
            cdp_registration: RefCell::new(cdp_registration),
        })
    }

    pub(crate) fn set_size(&self, width: f32, height: f32, scale: f32) {
        if self.closed.get() {
            return;
        }
        let width = (width.max(1.0).round() as i32).max(1);
        let height = (height.max(1.0).round() as i32).max(1);
        let scale = if scale.is_finite() && scale >= 1.0 {
            scale
        } else {
            1.0
        };

        let size_changed = self.size.get() != (width, height);
        let scale_changed = (self.scale.get() - scale).abs() > f32::EPSILON;
        if !size_changed && !scale_changed {
            return;
        }

        self.size.set((width, height));
        self.scale.set(scale);

        if let Ok(mut shared_size) = self.shared.size.lock() {
            *shared_size = (width, height);
        }
        if let Ok(mut shared_scale) = self.shared.scale.lock() {
            *shared_scale = scale;
        }

        if let Some(host) = self.browser.host() {
            if scale_changed {
                host.notify_screen_info_changed();
            }
            host.was_resized();
        }
    }

    pub(crate) fn load_url(&self, url: &str) {
        trace(&format!("load_url {url}"));
        if self.closed.get() {
            return;
        }
        self.shared.mark_load_began();
        // Shown only: the committed document changes when (and if) the load commits.
        self.shared.address.show(url);
        if let Some(frame) = self.browser.main_frame() {
            frame.load_url(Some(&CefString::from(url)));
        }
    }

    pub(crate) fn go_back(&self) {
        if !self.closed.get() {
            self.browser.go_back();
        }
    }

    pub(crate) fn go_forward(&self) {
        if !self.closed.get() {
            self.browser.go_forward();
        }
    }

    pub(crate) fn reload(&self) {
        if !self.closed.get() {
            self.browser.reload();
        }
    }

    pub(crate) fn url(&self) -> String {
        self.shared.address.url()
    }

    pub(crate) fn title(&self) -> String {
        self.shared
            .title
            .lock()
            .map(|t| t.clone())
            .unwrap_or_default()
    }

    pub(crate) fn can_go_back(&self) -> bool {
        self.shared.can_go_back.load(Ordering::Acquire)
    }

    pub(crate) fn can_go_forward(&self) -> bool {
        self.shared.can_go_forward.load(Ordering::Acquire)
    }

    /// Whether the page is loading, as CEF says: a flag of our own began as `true` and stayed so
    /// for a page that never reported a loading state (such as the first `about:blank`), so the
    /// reload glyph kept spinning. `on_loading_state_change` still repaints on every change.
    pub(crate) fn is_loading(&self) -> bool {
        !self.closed.get() && self.browser.is_loading() == 1
    }

    pub(crate) fn load_count(&self) -> u32 {
        self.shared.load_count.load(Ordering::Acquire)
    }

    pub(crate) fn frame_generation(&self) -> u64 {
        self.shared.frame_generation.load(Ordering::Acquire)
    }

    pub(crate) fn frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        if self.shared.frame_generation.load(Ordering::Acquire) <= last_generation {
            return None;
        }
        self.shared
            .frame
            .lock()
            .ok()?
            .copy_if_newer(last_generation)
    }

    pub(crate) fn take_frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        if self.shared.frame_generation.load(Ordering::Acquire) <= last_generation {
            return None;
        }
        self.shared
            .frame
            .lock()
            .ok()?
            .take_if_newer(last_generation)
    }

    pub(crate) fn page_state_generation(&self) -> u64 {
        self.shared.page_state_generation.load(Ordering::Acquire)
    }

    pub(crate) fn set_frame_rate(&self, frames_per_second: i32) {
        let frames_per_second = frames_per_second.max(1);
        self.frame_rate.set(frames_per_second);
        if self.closed.get() || self.keeps_running_hidden() {
            return;
        }
        if let Some(host) = self.browser.host() {
            host.set_windowless_frame_rate(frames_per_second);
        }
    }

    /// Whether the view is hidden but its page keeps running.
    fn keeps_running_hidden(&self) -> bool {
        self.hidden.get() && self.hidden_mode.get() == crate::HiddenMode::KeepRunning
    }

    pub(crate) fn cursor(&self) -> CursorKind {
        cursor_from_u8(self.shared.cursor.load(Ordering::Acquire))
    }

    pub(crate) fn on_frame(&self, callback: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_frame.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_load_end(&self, callback: impl Fn(&str, i32) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_load_end.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_load_error(
        &self,
        callback: impl Fn(&LoadError, bool) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_load_error.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_load_start(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_load_start.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_address_change(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_address_change.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_document_start(
        &self,
        callback: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_document_start.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_toolbar_response(
        &self,
        callback: impl Fn(crate::ToolbarResponse) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.toolbar_response.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn load_error(&self) -> Option<LoadError> {
        self.shared.load_error.lock().ok().and_then(|e| e.clone())
    }

    pub(crate) fn on_context_menu(
        &self,
        callback: impl Fn(ContextMenuEvent) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_context_menu.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_open_tab(
        &self,
        callback: impl Fn(crate::NewTabRequest) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_open_tab.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn request_policy(&self) -> SharedRequestPolicy {
        self.shared.request_policy.clone()
    }

    pub(crate) fn set_navigation_origin(&self, origin: Option<String>) {
        if let Ok(mut slot) = self.shared.navigation_origin.lock() {
            *slot = origin;
        }
    }

    pub(crate) fn on_console_message(
        &self,
        callback: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_console_message.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_favicon(&self, callback: impl Fn(&str, Vec<u8>) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_favicon.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_document_favicon(
        &self,
        callback: impl Fn(u64, &str, Vec<u8>) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_document_favicon.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_document_commit(&self, callback: impl Fn(u64, &str) + Send + Sync + 'static) {
        if let Ok(mut slot) = self.shared.on_document_commit.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn on_document_address_change(
        &self,
        callback: impl Fn(u64, &str) + Send + Sync + 'static,
    ) {
        if let Ok(mut slot) = self.shared.on_document_address_change.lock() {
            *slot = Some(Arc::new(callback));
        }
    }

    pub(crate) fn execute_javascript(&self, code: &str) {
        if self.closed.get() {
            return;
        }
        if let Some(frame) = self.browser.main_frame() {
            frame.execute_java_script(
                Some(&CefString::from(code)),
                Some(&CefString::from("conn://annotations")),
                0,
            );
        }
    }

    pub(crate) fn set_hidden(&self, hidden: bool) {
        let mode = self.hidden_mode.get();
        trace(&format!("set_hidden {hidden} ({mode:?})"));
        if self.closed.get() || self.hidden.get() == hidden {
            return;
        }
        self.hidden.set(hidden);
        let Some(host) = self.browser.host() else {
            return;
        };
        host.set_audio_muted(i32::from(hidden));
        match mode {
            // `WasHidden` makes the page hidden to Blink: its timers are throttled to once a
            // second and its renderer may be backgrounded.
            crate::HiddenMode::Suspend => host.was_hidden(i32::from(hidden)),
            // The page stays visible to Chromium, so its timers, streams and script calls run
            // as when shown. Only painting stops: the fewest frames Chromium makes, none kept.
            crate::HiddenMode::KeepRunning => {
                self.shared
                    .paint_suppressed
                    .store(hidden, Ordering::Release);
                let rate = if hidden { 1 } else { self.frame_rate.get() };
                host.set_windowless_frame_rate(rate);
                if hidden {
                    host.set_focus(0);
                }
            }
        }
        if !hidden {
            host.invalidate(PaintElementType::VIEW);
        }
    }

    pub(crate) fn is_hidden(&self) -> bool {
        self.hidden.get()
    }

    pub(crate) fn set_hidden_mode(&self, mode: crate::HiddenMode) {
        if self.hidden_mode.get() == mode {
            return;
        }
        // A hidden view shows under its old mode first, so nothing of that mode stays applied.
        let hidden = self.hidden.get();
        if hidden {
            self.set_hidden(false);
        }
        self.hidden_mode.set(mode);
        if hidden {
            self.set_hidden(true);
        }
    }

    pub(crate) fn hidden_mode(&self) -> crate::HiddenMode {
        self.hidden_mode.get()
    }

    pub(crate) fn windowless_frame_rate(&self) -> i32 {
        if self.closed.get() {
            return 0;
        }
        self.browser
            .host()
            .map_or(0, |host| host.windowless_frame_rate())
    }

    pub(crate) fn is_audio_muted(&self) -> bool {
        !self.closed.get()
            && self
                .browser
                .host()
                .is_some_and(|host| host.is_audio_muted() == 1)
    }

    pub(crate) fn set_focus(&self, focused: bool) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            host.set_focus(i32::from(focused));
        }
    }

    pub(crate) fn send_mouse_move(&self, x: i32, y: i32, modifiers: Modifiers, mouse_leave: bool) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let event = cef::MouseEvent {
                x,
                y,
                modifiers: modifiers_to_cef_flags(modifiers),
            };
            host.send_mouse_move_event(Some(&event), i32::from(mouse_leave));
        }
    }

    pub(crate) fn send_mouse_down(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let event = cef::MouseEvent {
                x,
                y,
                modifiers: modifiers_to_cef_flags(modifiers),
            };
            host.send_mouse_click_event(
                Some(&event),
                mouse_button_to_cef(button),
                0,
                click_count.max(1),
            );
        }
    }

    pub(crate) fn send_mouse_up(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let event = cef::MouseEvent {
                x,
                y,
                modifiers: modifiers_to_cef_flags(modifiers),
            };
            host.send_mouse_click_event(
                Some(&event),
                mouse_button_to_cef(button),
                1,
                click_count.max(1),
            );
        }
    }

    pub(crate) fn send_mouse_wheel(
        &self,
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        modifiers: Modifiers,
    ) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let event = cef::MouseEvent {
                x,
                y,
                modifiers: modifiers_to_cef_flags(modifiers),
            };
            host.send_mouse_wheel_event(Some(&event), delta_x, delta_y);
        }
    }

    pub(crate) fn send_precise_mouse_wheel(
        &self,
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        modifiers: Modifiers,
    ) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let event = cef::MouseEvent {
                x,
                y,
                modifiers: modifiers_to_cef_flags(modifiers)
                    | cef::sys::cef_event_flags_t::EVENTFLAG_PRECISION_SCROLLING_DELTA.0,
            };
            host.send_mouse_wheel_event(Some(&event), delta_x, delta_y);
        }
    }

    pub(crate) fn send_key_event(&self, event: KeyEvent) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            let cef_event = cef::KeyEvent {
                type_: match event.kind {
                    KeyEventKind::RawKeyDown => KeyEventType::RAWKEYDOWN,
                    KeyEventKind::KeyDown => KeyEventType::KEYDOWN,
                    KeyEventKind::KeyUp => KeyEventType::KEYUP,
                    KeyEventKind::Char => KeyEventType::CHAR,
                },
                modifiers: modifiers_to_cef_flags(event.modifiers),
                windows_key_code: event.windows_key_code,
                native_key_code: event.native_key_code,
                // Per CEF's `cef_key_event_t`, `is_system_key` is a Windows-only flag and
                // must always be false on macOS.
                is_system_key: 0,
                character: event.character,
                unmodified_character: event.unmodified_character,
                focus_on_editable_field: 0,
                ..Default::default()
            };
            host.send_key_event(Some(&cef_event));
        }
    }

    pub(crate) fn send_cdp_fire_and_forget(&self, method: &str, params: serde_json::Value) -> bool {
        if self.closed.get() {
            return false;
        }
        let Some(host) = self.browser.host() else {
            return false;
        };
        // Request id `0` is disjoint from `CdpCore`'s positive IDs (`1..`), so the empty
        // reply is dropped without growing `CdpCore::pending` or breaking after a detach.
        let payload = serde_json::json!({
            "id": 0,
            "method": method,
            "params": params,
        });
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            return false;
        };
        host.send_dev_tools_message(Some(bytes.as_slice())) != 0
    }

    /// Sends a host page's renderer one message through its current main frame. Must run on
    /// CEF's UI thread. Returns `false` when the view is closed or has no main frame.
    pub(crate) fn send_host_message(&self, message: &crate::host_page::BrowserMessage) -> bool {
        if self.closed.get() {
            return false;
        }
        let Some(frame) = self.browser.main_frame() else {
            return false;
        };
        let Ok(json) = serde_json::to_string(message) else {
            return false;
        };
        let Some(mut process_message) =
            process_message_create(Some(&CefString::from(crate::host_page::MESSAGE_NAME)))
        else {
            return false;
        };
        let Some(args) = process_message.argument_list() else {
            return false;
        };
        if args.set_string(0, Some(&CefString::from(json.as_str()))) != 1 {
            return false;
        }
        frame.send_process_message(ProcessId::RENDERER, Some(&mut process_message));
        true
    }

    /// Runs `command` in the focused frame (or the main frame) and returns that frame's
    /// identifier. Fails when the view is closed or has no frame to run it in.
    pub(crate) fn execute_edit_command(
        &self,
        command: EditCommand,
    ) -> Result<String, crate::EditCommandError> {
        if self.closed.get() {
            return Err(crate::EditCommandError::Closed);
        }
        let frame = self
            .browser
            .focused_frame()
            .or_else(|| self.browser.main_frame());
        let Some(frame) = frame else {
            return Err(crate::EditCommandError::NoFrame);
        };
        let identifier = CefString::from(&frame.identifier()).to_string();
        match command {
            EditCommand::Copy => frame.copy(),
            EditCommand::Cut => frame.cut(),
            EditCommand::Paste => frame.paste(),
            EditCommand::SelectAll => frame.select_all(),
            EditCommand::Undo => frame.undo(),
            EditCommand::Redo => frame.redo(),
        }
        Ok(identifier)
    }

    /// The identifiers of the frames keyboard and pointer input to the view reaches: the
    /// focused frame (a cross-process iframe included) and the main frame. Empty when closed.
    pub(crate) fn input_target_frames(&self) -> Vec<String> {
        if self.closed.get() {
            return Vec::new();
        }
        let mut frames: Vec<String> = [self.browser.focused_frame(), self.browser.main_frame()]
            .into_iter()
            .flatten()
            .map(|frame| CefString::from(&frame.identifier()).to_string())
            .collect();
        frames.dedup();
        frames
    }

    /// Whether the frame `identifier` is still attached to the view.
    pub(crate) fn frame_attached(&self, identifier: &str) -> bool {
        !self.closed.get()
            && self
                .browser
                .frame_by_identifier(Some(&CefString::from(identifier)))
                .is_some_and(|frame| frame.is_valid() == 1)
    }

    /// Sends the renderer of frame `identifier` an input fence: once the renderer has handled
    /// everything sent to it before, it answers with [`crate::host_page::HostSignal::SealFenceAck`]
    /// for `fence`. Returns `false` when the view is closed or the frame is gone.
    pub(crate) fn send_seal_fence(&self, identifier: &str, fence: u64) -> bool {
        if self.closed.get() {
            return false;
        }
        let Some(frame) = self
            .browser
            .frame_by_identifier(Some(&CefString::from(identifier)))
            .filter(|frame| frame.is_valid() == 1)
        else {
            return false;
        };
        let Some(mut message) =
            process_message_create(Some(&CefString::from(crate::host_page::SEAL_FENCE_NAME)))
        else {
            return false;
        };
        let Some(args) = message.argument_list() else {
            return false;
        };
        if args.set_string(0, Some(&CefString::from(fence.to_string().as_str()))) != 1 {
            return false;
        }
        frame.send_process_message(ProcessId::RENDERER, Some(&mut message));
        true
    }

    pub(crate) fn cdp(&self) -> Option<CdpHandle> {
        (!self.closed.get()).then(|| self.cdp_handle.clone())
    }

    pub(crate) fn size(&self) -> (i32, i32) {
        self.size.get()
    }

    pub(crate) fn scale(&self) -> f32 {
        self.scale.get()
    }

    /// A thread-safe handle on this page's automation channel: CDP, dialogs and file pickers.
    pub(crate) fn control(&self) -> Option<MacPageControl> {
        (!self.closed.get()).then(|| MacPageControl {
            shared: self.shared.clone(),
            cdp: self.cdp_handle.clone(),
        })
    }

    pub(crate) fn close_inner(&self) {
        if self.closed.replace(true) {
            return;
        }
        if let Ok(mut core) = self.cdp_core.lock() {
            core.close();
        }
        let _ = self.cdp_registration.borrow_mut().take();
        if let Some(pending) = self
            .shared
            .pending_js_dialog
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            run_on_ui_thread(Box::new(move || pending.callback.0.cont(0, None)));
        }
        if let Some(pending) = self
            .shared
            .pending_file_chooser
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        {
            run_on_ui_thread(Box::new(move || pending.callback.0.cancel()));
        }
        self.release_host_ui();
        if let Ok(mut slot) = self.shared.on_frame.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_load_end.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_load_error.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_address_change.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_console_message.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_favicon.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_document_favicon.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_document_commit.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_document_address_change.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_open_tab.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.on_dialog_change.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.host_signals.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.shared.devtools_inbound.lock() {
            slot.take();
        }
        if let Some(host) = self.browser.host() {
            // Never a native DevTools window in host mode: there is none to close.
            if !self.shared.host_mode {
                host.close_dev_tools();
            }
            host.close_browser(1);
        }
    }

    /// Answers a host page's dialog `id` once; later answers, and answers to a dialog CEF
    /// already dismissed, return `false` and do nothing.
    pub(crate) fn answer_host_dialog(&self, id: u64, accept: bool, text: Option<&str>) -> bool {
        let callback = self
            .shared
            .host_dialogs
            .lock()
            .ok()
            .and_then(|mut dialogs| dialogs.remove(&id));
        let Some(callback) = callback else {
            return false;
        };
        let text = text.map(str::to_owned);
        run_on_ui_thread(Box::new(move || {
            let input = text.as_deref().map(CefString::from);
            callback.0.cont(i32::from(accept), input.as_ref());
        }))
    }

    /// Answers a host page's picker `id` once: `paths` empty cancels it. A download continues
    /// to `paths[0]` with no Save panel (`show_dialog = 0`); cancelled, its callback is released
    /// unexecuted, which cancels the download without writing anything.
    pub(crate) fn answer_host_picker(&self, id: u64, paths: &[String]) -> bool {
        let picker = self
            .shared
            .host_pickers
            .lock()
            .ok()
            .and_then(|mut pickers| pickers.remove(&id));
        let Some(picker) = picker else {
            return false;
        };
        let paths = paths.to_vec();
        run_on_ui_thread(Box::new(move || match picker {
            HostPicker::File(callback) if paths.is_empty() => callback.0.cancel(),
            HostPicker::File(callback) => {
                let mut list = CefStringList::new();
                for path in &paths {
                    list.append(path);
                }
                callback.0.cont(Some(&mut list));
            }
            HostPicker::Download(callback) => match paths.first() {
                Some(path) if !path.is_empty() => {
                    callback.0.cont(Some(&CefString::from(path.as_str())), 0);
                }
                // Never `cont("")`: CEF would download into a temporary directory.
                _ => drop(callback),
            },
        }))
    }

    /// Answers a host page's right-click menu `id` once: `Some(command)` runs it, `None`
    /// cancels. Later answers, and answers to a menu CEF dismissed, return `false`.
    pub(crate) fn answer_host_menu(&self, id: u64, command: Option<i32>) -> bool {
        let reply = self
            .shared
            .host_menus
            .lock()
            .ok()
            .and_then(|mut menus| menus.remove(&id));
        let Some(reply) = reply else {
            return false;
        };
        run_on_ui_thread(Box::new(move || match command {
            Some(command) => reply.choose(command),
            None => reply.cancel(),
        }))
    }

    /// Cancels every dialog, picker and download a host page still holds.
    fn release_host_ui(&self) {
        let menus = self
            .shared
            .host_menus
            .lock()
            .map(|mut menus| std::mem::take(&mut *menus))
            .unwrap_or_default();
        if !menus.is_empty() {
            // Each reply cancels its menu when dropped.
            run_on_ui_thread(Box::new(move || drop(menus)));
        }
        let dialogs = self
            .shared
            .host_dialogs
            .lock()
            .map(|mut dialogs| std::mem::take(&mut *dialogs))
            .unwrap_or_default();
        let pickers = self
            .shared
            .host_pickers
            .lock()
            .map(|mut pickers| std::mem::take(&mut *pickers))
            .unwrap_or_default();
        if dialogs.is_empty() && pickers.is_empty() {
            return;
        }
        run_on_ui_thread(Box::new(move || {
            for callback in dialogs.into_values() {
                callback.0.cont(0, None);
            }
            for picker in pickers.into_values() {
                match picker {
                    HostPicker::File(callback) => callback.0.cancel(),
                    HostPicker::Download(callback) => drop(callback),
                }
            }
        }));
    }

    /// Opens Chrome DevTools in a separate window, inspecting the element at `inspect_at`
    /// (view coordinates) when given.
    pub(crate) fn show_dev_tools(&self, inspect_at: Option<(i32, i32)>) {
        // A host page never opens a native DevTools window (`crate::devtools`).
        if self.closed.get() || self.shared.host_mode {
            return;
        }
        open_dev_tools(&self.browser, inspect_at);
    }

    /// Closes the DevTools window, if open.
    pub(crate) fn close_dev_tools(&self) {
        if self.closed.get() {
            return;
        }
        if let Some(host) = self.browser.host() {
            host.close_dev_tools();
        }
    }

    /// Returns `true` while a DevTools window is open for this view.
    pub(crate) fn has_dev_tools(&self) -> bool {
        !self.closed.get()
            && self
                .browser
                .host()
                .is_some_and(|host| host.has_dev_tools() == 1)
    }
}

impl Drop for MacBrowserView {
    fn drop(&mut self) {
        self.close_inner();
    }
}

fn modifiers_to_cef_flags(modifiers: Modifiers) -> u32 {
    use cef::sys::cef_event_flags_t;
    let mut flags: u32 = 0;
    if modifiers.shift {
        flags |= cef_event_flags_t::EVENTFLAG_SHIFT_DOWN.0;
    }
    if modifiers.control {
        flags |= cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0;
    }
    if modifiers.alt {
        flags |= cef_event_flags_t::EVENTFLAG_ALT_DOWN.0;
    }
    if modifiers.command {
        flags |= cef_event_flags_t::EVENTFLAG_COMMAND_DOWN.0;
    }
    if modifiers.left_button {
        flags |= cef_event_flags_t::EVENTFLAG_LEFT_MOUSE_BUTTON.0;
    }
    if modifiers.middle_button {
        flags |= cef_event_flags_t::EVENTFLAG_MIDDLE_MOUSE_BUTTON.0;
    }
    if modifiers.right_button {
        flags |= cef_event_flags_t::EVENTFLAG_RIGHT_MOUSE_BUTTON.0;
    }
    if modifiers.is_repeat {
        flags |= cef_event_flags_t::EVENTFLAG_IS_REPEAT.0;
    }
    flags
}

fn mouse_button_to_cef(button: MouseButton) -> MouseButtonType {
    match button {
        MouseButton::Left => MouseButtonType::LEFT,
        MouseButton::Middle => MouseButtonType::MIDDLE,
        MouseButton::Right => MouseButtonType::RIGHT,
    }
}

fn cef_cursor_to_kind(cursor: CursorType) -> CursorKind {
    match cursor {
        CursorType::HAND => CursorKind::Pointer,
        CursorType::IBEAM => CursorKind::Text,
        CursorType::CROSS => CursorKind::Crosshair,
        CursorType::MOVE => CursorKind::Move,
        CursorType::WAIT => CursorKind::Wait,
        CursorType::NOTALLOWED | CursorType::NODROP => CursorKind::NotAllowed,
        CursorType::GRAB => CursorKind::Grab,
        CursorType::GRABBING => CursorKind::Grabbing,
        CursorType::EASTRESIZE | CursorType::WESTRESIZE | CursorType::EASTWESTRESIZE => {
            CursorKind::ResizeEW
        }
        CursorType::NORTHRESIZE | CursorType::SOUTHRESIZE | CursorType::NORTHSOUTHRESIZE => {
            CursorKind::ResizeNS
        }
        CursorType::NORTHEASTRESIZE
        | CursorType::SOUTHWESTRESIZE
        | CursorType::NORTHEASTSOUTHWESTRESIZE => CursorKind::ResizeNESW,
        CursorType::NORTHWESTRESIZE
        | CursorType::SOUTHEASTRESIZE
        | CursorType::NORTHWESTSOUTHEASTRESIZE => CursorKind::ResizeNWSE,
        CursorType::COLUMNRESIZE => CursorKind::ResizeCol,
        CursorType::ROWRESIZE => CursorKind::ResizeRow,
        CursorType::VERTICALTEXT => CursorKind::VerticalText,
        CursorType::CONTEXTMENU => CursorKind::ContextMenu,
        CursorType::ALIAS => CursorKind::Alias,
        CursorType::COPY => CursorKind::Copy,
        _ => CursorKind::Default,
    }
}

fn cursor_to_u8(kind: CursorKind) -> u8 {
    match kind {
        CursorKind::Default => 0,
        CursorKind::Pointer => 1,
        CursorKind::Text => 2,
        CursorKind::Crosshair => 3,
        CursorKind::Move => 4,
        CursorKind::Wait => 5,
        CursorKind::NotAllowed => 6,
        CursorKind::Grab => 7,
        CursorKind::Grabbing => 8,
        CursorKind::ResizeEW => 9,
        CursorKind::ResizeNS => 10,
        CursorKind::ResizeNESW => 11,
        CursorKind::ResizeNWSE => 12,
        CursorKind::ResizeCol => 13,
        CursorKind::ResizeRow => 14,
        CursorKind::VerticalText => 15,
        CursorKind::ContextMenu => 16,
        CursorKind::Alias => 17,
        CursorKind::Copy => 18,
    }
}

fn cursor_from_u8(raw: u8) -> CursorKind {
    match raw {
        1 => CursorKind::Pointer,
        2 => CursorKind::Text,
        3 => CursorKind::Crosshair,
        4 => CursorKind::Move,
        5 => CursorKind::Wait,
        6 => CursorKind::NotAllowed,
        7 => CursorKind::Grab,
        8 => CursorKind::Grabbing,
        9 => CursorKind::ResizeEW,
        10 => CursorKind::ResizeNS,
        11 => CursorKind::ResizeNESW,
        12 => CursorKind::ResizeNWSE,
        13 => CursorKind::ResizeCol,
        14 => CursorKind::ResizeRow,
        15 => CursorKind::VerticalText,
        16 => CursorKind::ContextMenu,
        17 => CursorKind::Alias,
        18 => CursorKind::Copy,
        _ => CursorKind::Default,
    }
}

/// Opens Chrome DevTools for `browser` in its own top-level window, inspecting the element at
/// `inspect_at` (view coordinates) when given. A DevTools window that is already open is
/// brought forward by CEF.
fn open_dev_tools(browser: &Browser, inspect_at: Option<(i32, i32)>) {
    let Some(host) = browser.host() else {
        return;
    };
    let window_info = WindowInfo {
        runtime_style: RuntimeStyle::ALLOY,
        window_name: CefString::from("Developer Tools"),
        ..WindowInfo::default()
    };
    let settings = BrowserSettings::default();
    let point = inspect_at.map(|(x, y)| Point { x, y });
    host.show_dev_tools(Some(&window_info), None, Some(&settings), point.as_ref());
}

wrap_client! {
    struct ViewClient {
        render: RenderHandler,
        life: LifeSpanHandler,
        loads: LoadHandler,
        display: DisplayHandler,
        menu: ContextMenuHandler,
        downloads: DownloadHandler,
        requests: RequestHandler,
        jsdialog: JsdialogHandler,
        dialogs: DialogHandler,
        shared: Arc<Shared>,
    }

    impl Client {
        // Only host pages' renderers send these (`crate::host_page`); other views ignore them.
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> c_int {
            let Some(message) = message else {
                return 0;
            };
            let name = CefString::from(&message.name()).to_string();
            // An input fence's answer may come from any frame's renderer (a focused
            // cross-process iframe's included): it carries only the fence's number.
            if name == crate::host_page::SEAL_FENCE_ACK_NAME {
                if frame.is_none() || self.shared.devtools_frontend {
                    return 0;
                }
                let fence = message
                    .argument_list()
                    .map(|args| CefString::from(&args.string(0)).to_string())
                    .and_then(|text| text.parse::<u64>().ok());
                if let Some(fence) = fence {
                    self.shared
                        .host_signal(crate::host_page::HostSignal::SealFenceAck { fence });
                }
                return 1;
            }
            // Only the main frame's renderer speaks for the page, never a subframe's.
            let Some(frame) = frame.filter(|f| f.is_main() == 1) else {
                return 0;
            };
            if name == crate::host_page::DEVTOOLS_MESSAGE_NAME {
                // Only a companion's bundled frontend talks to the DevTools bridge.
                let trusted = self.shared.devtools_frontend
                    && crate::host_page::is_devtools_frontend_url(
                        &CefString::from(&frame.url()).to_string(),
                    );
                if !trusted {
                    return 0;
                }
                let text = message
                    .argument_list()
                    .map(|args| CefString::from(&args.string(0)).to_string())
                    .unwrap_or_default();
                let inbound = self
                    .shared
                    .devtools_inbound
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone());
                if let Some(inbound) = inbound {
                    inbound(&text);
                }
                return 1;
            }
            if name != crate::host_page::MESSAGE_NAME || self.shared.devtools_frontend {
                return 0;
            }
            let json = message
                .argument_list()
                .map(|args| CefString::from(&args.string(0)).to_string())
                .unwrap_or_default();
            if let Ok(parsed) = serde_json::from_str::<crate::host_page::RendererMessage>(&json) {
                self.shared
                    .host_signal(crate::host_page::HostSignal::Renderer(parsed));
            }
            1
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.requests.clone())
        }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(self.menu.clone())
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(self.downloads.clone())
        }
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render.clone())
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.life.clone())
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.loads.clone())
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.display.clone())
        }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(self.jsdialog.clone())
        }
        fn dialog_handler(&self) -> Option<DialogHandler> {
            Some(self.dialogs.clone())
        }
    }
}

wrap_dev_tools_message_observer! {
    struct ViewDevToolsObserver {
        cdp: Arc<Mutex<CdpCore>>,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            _browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> c_int {
            if let Some(bytes) = message
                && let Ok(mut core) = self.cdp.lock()
            {
                core.on_message(bytes);
            }
            1
        }

        fn on_dev_tools_agent_detached(&self, _browser: Option<&mut Browser>) {
            if let Ok(mut core) = self.cdp.lock() {
                // CEF reattaches the agent on the next send to this browser.
                core.fail_pending("DevTools agent detached.");
            }
        }
    }
}

wrap_jsdialog_handler! {
    struct ViewJsDialogHandler {
        shared: Arc<Shared>,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            _origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message_text: Option<&CefString>,
            default_prompt_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            suppress_message: Option<&mut c_int>,
        ) -> c_int {
            if self.shared.host_mode {
                let Some(callback) = callback else {
                    // Nothing to answer with: suppress it, which reads as "cancel", rather than
                    // let CEF show a native dialog.
                    if let Some(suppress) = suppress_message {
                        *suppress = 1;
                    }
                    return 0;
                };
                let message = message_text.map(ToString::to_string).unwrap_or_default();
                let kind = if dialog_type == JsdialogType::CONFIRM {
                    conn_web_proto::DialogKind::Confirm { message }
                } else if dialog_type == JsdialogType::PROMPT {
                    conn_web_proto::DialogKind::Prompt {
                        message,
                        default_text: default_prompt_text
                            .map(ToString::to_string)
                            .unwrap_or_default(),
                    }
                } else {
                    conn_web_proto::DialogKind::Alert { message }
                };
                self.shared.hold_host_dialog(kind, callback);
                return 1;
            }
            if !self.shared.intercept_dialogs.load(Ordering::Acquire) {
                return 0;
            }
            let Some(callback) = callback else {
                return 0;
            };
            let kind = if dialog_type == JsdialogType::CONFIRM {
                "confirm"
            } else if dialog_type == JsdialogType::PROMPT {
                "prompt"
            } else {
                "alert"
            };
            let info = JsDialogInfo {
                dialog_type: kind.to_owned(),
                message: message_text.map(ToString::to_string).unwrap_or_default(),
                default_value: default_prompt_text
                    .map(ToString::to_string)
                    .unwrap_or_default(),
            };
            if let Ok(mut slot) = self.shared.pending_js_dialog.lock() {
                *slot = Some(PendingJsDialog {
                    info,
                    callback: SendJsDialogCallback(callback.clone()),
                });
            }
            self.shared.notify_dialog_change();
            self.shared.notify_frame();
            1
        }

        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            message_text: Option<&CefString>,
            is_reload: c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> c_int {
            if self.shared.host_mode {
                // With no callback there is nothing to answer, and no native dialog either.
                if let Some(callback) = callback {
                    self.shared.hold_host_dialog(
                        conn_web_proto::DialogKind::BeforeUnload {
                            is_reload: is_reload != 0,
                        },
                        callback,
                    );
                }
                return 1;
            }
            if !self.shared.intercept_dialogs.load(Ordering::Acquire) {
                return 0;
            }
            let Some(callback) = callback else {
                return 0;
            };
            let info = JsDialogInfo {
                dialog_type: "beforeunload".to_owned(),
                message: message_text.map(ToString::to_string).unwrap_or_default(),
                default_value: String::new(),
            };
            if let Ok(mut slot) = self.shared.pending_js_dialog.lock() {
                *slot = Some(PendingJsDialog {
                    info,
                    callback: SendJsDialogCallback(callback.clone()),
                });
            }
            self.shared.notify_dialog_change();
            self.shared.notify_frame();
            1
        }

        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            if self.shared.host_mode {
                // CEF dismissed the page's dialogs: release their callbacks, and tell the host
                // so a late answer is refused rather than run.
                let dismissed = self
                    .shared
                    .host_dialogs
                    .lock()
                    .map(|mut dialogs| std::mem::take(&mut *dialogs))
                    .unwrap_or_default();
                if !dismissed.is_empty() {
                    let ids = dismissed.keys().copied().collect();
                    drop(dismissed);
                    self.shared
                        .host_signal(crate::host_page::HostSignal::DialogsReset { ids });
                }
                return;
            }
            let cleared = self
                .shared
                .pending_js_dialog
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .is_some();
            if cleared {
                self.shared.notify_dialog_change();
            }
        }

        fn on_dialog_closed(&self, _browser: Option<&mut Browser>) {
            let cleared = self
                .shared
                .pending_js_dialog
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .is_some();
            if cleared {
                self.shared.notify_dialog_change();
            }
        }
    }
}

/// RAII guard for a `cef_string_t` populated by `cef_string_list_value`, ensuring its
/// heap-allocated UTF-16 buffer is always freed via `cef_string_utf16_clear`.
struct OwnedCefStringUtf16(cef::sys::cef_string_t);

impl Drop for OwnedCefStringUtf16 {
    fn drop(&mut self) {
        // SAFETY: `self.0` was populated by `cef_string_list_value`; `cef_string_utf16_clear`
        // invokes its destructor (if present) and zeroes the struct.
        unsafe { cef::sys::cef_string_utf16_clear(&raw mut self.0) };
    }
}

fn read_cef_string_list(list: &mut CefStringList) -> Vec<String> {
    let raw: *mut cef::sys::_cef_string_list_t = list.into();
    // SAFETY: `raw` comes from a live borrowed `CefStringList` during CEF callbacks;
    // `cef_string_list_size` and `cef_string_list_value` only read entries without freeing `raw`,
    // and each copied `cef_string_t` is freed by `OwnedCefStringUtf16::drop`.
    unsafe {
        if raw.is_null() {
            return Vec::new();
        }
        let count = cef::sys::cef_string_list_size(raw);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let mut raw_value = std::mem::zeroed();
            if cef::sys::cef_string_list_value(raw, i, &raw mut raw_value) > 0 {
                let owned = OwnedCefStringUtf16(raw_value);
                out.push(CefString::from(std::ptr::from_ref(&owned.0)).to_string());
            }
        }
        out
    }
}

wrap_dialog_handler! {
    struct ViewDialogHandler {
        shared: Arc<Shared>,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            mode: FileDialogMode,
            _title: Option<&CefString>,
            default_file_path: Option<&CefString>,
            accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> c_int {
            if self.shared.host_mode {
                // Never a native panel. With no callback there is nothing to answer.
                let Some(callback) = callback else {
                    return 1;
                };
                let mode = if mode == FileDialogMode::OPEN_MULTIPLE {
                    conn_web_proto::PickerMode::OpenMultiple
                } else if mode == FileDialogMode::OPEN_FOLDER {
                    conn_web_proto::PickerMode::OpenFolder
                } else if mode == FileDialogMode::SAVE {
                    conn_web_proto::PickerMode::Save
                } else {
                    conn_web_proto::PickerMode::Open
                };
                let accept_types = accept_filters.map(read_cef_string_list).unwrap_or_default();
                let default_name = default_file_path
                    .map(ToString::to_string)
                    .and_then(|path| {
                        std::path::Path::new(&path)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                    })
                    .filter(|name| !name.is_empty());
                self.shared.hold_host_picker(
                    HostPicker::File(SendFileDialogCallback(callback.clone())),
                    mode,
                    accept_types,
                    default_name,
                );
                return 1;
            }
            if !self.shared.intercept_file_dialogs.load(Ordering::Acquire) {
                return 0;
            }
            let Some(callback) = callback else {
                return 0;
            };
            let accept = accept_filters
                .map(read_cef_string_list)
                .unwrap_or_default()
                .join(",");
            let info = FileChooserInfo {
                multiple: mode == FileDialogMode::OPEN_MULTIPLE,
                accept,
            };
            if let Ok(mut slot) = self.shared.pending_file_chooser.lock() {
                *slot = Some(PendingFileChooser {
                    info,
                    callback: SendFileDialogCallback(callback.clone()),
                });
            }
            self.shared.notify_dialog_change();
            1
        }
    }
}

unsafe extern "C" {
    fn conn_web_pasteboard_set_string(utf8: *const c_char) -> bool;
    fn conn_web_pasteboard_set_png(bytes: *const u8, length: usize) -> bool;
    fn conn_web_open_url(utf8: *const c_char) -> bool;
}

/// Puts `text` on the macOS general pasteboard.
fn copy_text(text: &str) {
    let Ok(text) = CString::new(text) else {
        return;
    };
    // SAFETY: `text` is a valid NUL-terminated string alive through the call; the shim only
    // reads it.
    let _ = unsafe { conn_web_pasteboard_set_string(text.as_ptr()) };
}

/// Puts PNG image bytes on the macOS general pasteboard.
fn copy_png(png: &[u8]) {
    // SAFETY: `png` is a live slice, and the shim copies `length` bytes from it before returning.
    let _ = unsafe { conn_web_pasteboard_set_png(png.as_ptr(), png.len()) };
}

/// Opens an `http(s)` URL in the user's default browser. Other schemes are never handed to
/// the system.
fn open_external(url: &str) {
    if !context_menu::is_web_url(url) {
        return;
    }
    let Ok(url) = CString::new(url) else {
        return;
    };
    // SAFETY: `url` is a valid NUL-terminated string alive through the call; the shim only
    // reads it.
    let _ = unsafe { conn_web_open_url(url.as_ptr()) };
}

fn cef_string(value: &CefStringUserfree) -> String {
    CefString::from(value).to_string()
}

/// The parts of a right-click that decide which items Conn adds.
fn menu_params(params: &ContextMenuParams) -> MenuParams {
    MenuParams {
        link_url: cef_string(&params.link_url()),
        unfiltered_link_url: cef_string(&params.unfiltered_link_url()),
        source_url: cef_string(&params.source_url()),
        is_image: params.media_type() == ContextMenuMediaType::IMAGE
            || params.has_image_contents() == 1,
    }
}

wrap_download_image_callback! {
    struct CopyImageCallback;

    impl DownloadImageCallback {
        // Re-encodes the fetched image as PNG, which covers `data:` and `http(s)` sources alike.
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            _http_status_code: c_int,
            image: Option<&mut Image>,
        ) {
            let Some(image) = image else {
                return;
            };
            let Some(png) = image.as_png(1.0, 1, None, None) else {
                return;
            };
            let mut bytes = vec![0_u8; png.size()];
            if png.data(Some(&mut bytes), 0) == bytes.len() && !bytes.is_empty() {
                copy_png(&bytes);
            }
        }
    }
}

/// The largest favicon, as PNG bytes, the browser hands to the host.
const MAX_FAVICON_PNG_BYTES: usize = 64 * 1024;

wrap_download_image_callback! {
    struct FaviconDownload {
        shared: Arc<Shared>,
        // The committed document that declared the icon.
        document: CommittedDocument,
    }

    impl DownloadImageCallback {
        // The browser fetched and decoded the page's declared icon; it comes back as PNG, whatever
        // the source format was. A failed fetch gives no image and nothing is reported, and an
        // icon that arrives after another main-frame document committed belongs to one that is
        // gone.
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            _http_status_code: c_int,
            image: Option<&mut Image>,
        ) {
            if !self.shared.address.is_committed(self.document.generation) {
                trace("favicon dropped: another document committed");
                return;
            }
            let Some(image) = image else {
                trace(&format!("favicon dropped: no image (HTTP {_http_status_code})"));
                return;
            };
            // CEF refuses (returns no PNG) unless both size out-parameters are given.
            let (mut width, mut height) = (0, 0);
            let Some(png) = image.as_png(2.0, 1, Some(&mut width), Some(&mut height)) else {
                trace("favicon dropped: no PNG");
                return;
            };
            let mut bytes = vec![0_u8; png.size()];
            if bytes.is_empty()
                || bytes.len() > MAX_FAVICON_PNG_BYTES
                || png.data(Some(&mut bytes), 0) != bytes.len()
            {
                return;
            }
            let CommittedDocument { generation, url } = &self.document;
            let plain = self
                .shared
                .on_favicon
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            let of_document = self
                .shared
                .on_document_favicon
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            match (plain, of_document) {
                (Some(plain), Some(of_document)) => {
                    plain(url, bytes.clone());
                    of_document(*generation, url, bytes);
                }
                (Some(plain), None) => plain(url, bytes),
                (None, Some(of_document)) => of_document(*generation, url, bytes),
                (None, None) => {}
            }
        }
    }
}

wrap_download_handler! {
    struct ViewDownloadHandler {
        shared: Arc<Shared>,
    }

    impl DownloadHandler {
        // CEF's default answer is "no", which cancels every download, "Save image as…" included.
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> c_int {
            1
        }

        // "Save image as…" (and any other download) asks where to save, starting in Downloads.
        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            _download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> c_int {
            let Some(callback) = callback else {
                return 0;
            };
            if self.shared.host_mode {
                // The host picks the destination: never a Save panel (`cont(.., 1)`), never
                // `cont("")` (a temporary directory). The callback waits for its answer, and is
                // released unexecuted, which cancels the download, if none comes.
                let default_name = suggested_name
                    .map(|n| n.to_string())
                    .filter(|name| !name.is_empty());
                self.shared.hold_host_picker(
                    HostPicker::Download(SendBeforeDownloadCallback(callback.clone())),
                    conn_web_proto::PickerMode::Save,
                    Vec::new(),
                    default_name,
                );
                return 1;
            }
            let name = suggested_name.map(|n| n.to_string()).unwrap_or_default();
            let name = if name.is_empty() { "download".to_owned() } else { name };
            let folder = std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join("Downloads"))
                .unwrap_or_default();
            let path = folder.join(name);
            callback.cont(Some(&CefString::from(path.to_string_lossy().as_ref())), 1);
            1
        }
    }
}

/// Chromium's menu model as plain items, submenus included.
fn read_menu(model: &MenuModel) -> Vec<RawMenuItem> {
    (0..model.count())
        .map(|index| {
            let kind = match model.type_at(index) {
                kind if kind == MenuItemType::SEPARATOR => RawKind::Separator,
                kind if kind == MenuItemType::CHECK => RawKind::Check,
                kind if kind == MenuItemType::RADIO => RawKind::Radio,
                kind if kind == MenuItemType::SUBMENU => RawKind::Submenu,
                _ => RawKind::Command,
            };
            RawMenuItem {
                kind,
                command_id: model.command_id_at(index),
                label: cef_string(&model.label_at(index)),
                enabled: model.is_enabled_at(index) == 1,
                visible: model.is_visible_at(index) == 1,
                checked: model.is_checked_at(index) == 1,
                children: if kind == RawKind::Submenu {
                    model
                        .sub_menu_at(index)
                        .map(|sub| read_menu(&sub))
                        .unwrap_or_default()
                } else {
                    Vec::new()
                },
            }
        })
        .collect()
}

/// CEF's menu callback, answered from the host (on the main thread, which is also CEF's UI
/// thread here).
struct MenuCallback(RunContextMenuCallback);

// SAFETY: CEF's windowless browser runs its UI on the main thread (`multi_threaded_message_loop`
// is off), and the host answers menus on that same thread. The wrapper only crosses threads as
// a plain value inside the reply handle, which is never used elsewhere.
unsafe impl Send for MenuCallback {}

wrap_context_menu_handler! {
    struct ViewContextMenu {
        shared: Arc<Shared>,
    }

    impl ContextMenuHandler {
        // Chromium's own items stay (Back, Forward, Reload, edit items). Conn removes Print and
        // View Source (separate windows), puts link and image items on top in Chrome's order,
        // and ends the menu with "Inspect".
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            let Some(model) = model else {
                return;
            };
            for id in context_menu::REMOVED_COMMAND_IDS {
                model.remove(id);
            }

            let leading = params
                .map(|p| context_menu::leading_entries(&menu_params(p)))
                .unwrap_or_default();
            for (index, entry) in leading.into_iter().enumerate() {
                match entry {
                    Entry::Item(command) => {
                        model.insert_item_at(
                            index,
                            command.id(),
                            Some(&CefString::from(command.label())),
                        );
                    }
                    Entry::Separator => {
                        model.insert_separator_at(index);
                    }
                }
            }

            model.add_separator();
            model.add_item(
                ContextCommand::Inspect.id(),
                Some(&CefString::from(ContextCommand::Inspect.label())),
            );

            let kinds: Vec<bool> = (0..model.count())
                .map(|i| model.type_at(i) == MenuItemType::SEPARATOR)
                .collect();
            for index in context_menu::separators_to_remove(&kinds) {
                model.remove_at(index);
            }
        }

        // The view is windowless, so Chromium cannot show a menu: it asks the host to, and waits
        // for one answer through `callback`. With no host menu registered, say "cancelled" so
        // later menus still work.
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> c_int {
            let (Some(params), Some(model), Some(callback)) = (params, model, callback) else {
                return 0;
            };
            if self.shared.host_mode {
                // A host page's menu goes to its controller, never to native UI or to an
                // in-process callback; it waits for one answer (`answer_host_menu`).
                let entries = menu::menu_entries(&read_menu(model));
                if !entries.iter().any(menu::MenuEntry::is_actionable) {
                    callback.cancel();
                    return 1;
                }
                let id = next_host_ui_id();
                let cef_callback = MenuCallback(callback.clone());
                let reply = ContextMenuReply::new(move |answer| match answer {
                    Answer::Choose(command_id) => cef_callback.0.cont(
                        command_id,
                        EventFlags::from(cef::sys::cef_event_flags_t::EVENTFLAG_NONE),
                    ),
                    Answer::Cancel => cef_callback.0.cancel(),
                });
                trace(&format!("host menu #{id} held"));
                if let Ok(mut menus) = self.shared.host_menus.lock() {
                    menus.insert(id, reply);
                }
                self.shared
                    .host_signal(crate::host_page::HostSignal::ContextMenu {
                        id,
                        x: params.xcoord(),
                        y: params.ycoord(),
                        entries: menu::to_proto(&entries),
                    });
                self.shared.notify_frame();
                return 1;
            }
            let host_menu = self
                .shared
                .on_context_menu
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            let Some(host_menu) = host_menu else {
                callback.cancel();
                return 1;
            };
            let entries = menu::menu_entries(&read_menu(model));
            if !entries.iter().any(menu::MenuEntry::is_actionable) {
                callback.cancel();
                return 1;
            }
            let cef_callback = MenuCallback(callback.clone());
            let reply = ContextMenuReply::new(move |answer| match answer {
                Answer::Choose(command_id) => cef_callback.0.cont(
                    command_id,
                    EventFlags::from(cef::sys::cef_event_flags_t::EVENTFLAG_NONE),
                ),
                Answer::Cancel => cef_callback.0.cancel(),
            });
            host_menu(ContextMenuEvent::Open(ContextMenuRequest {
                x: params.xcoord(),
                y: params.ycoord(),
                entries,
                reply,
            }));
            1
        }

        fn on_context_menu_dismissed(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
        ) {
            if self.shared.host_mode {
                // CEF dismissed whatever is still held (an answered menu is no longer held): its
                // callback is disconnected, so cancelling it on drop does nothing.
                let held = self
                    .shared
                    .host_menus
                    .lock()
                    .map(|mut menus| std::mem::take(&mut *menus))
                    .unwrap_or_default();
                for id in held.keys() {
                    self.shared
                        .host_signal(crate::host_page::HostSignal::ContextMenuDismissed { id: *id });
                }
                return;
            }
            let host_menu = self
                .shared
                .on_context_menu
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(host_menu) = host_menu {
                host_menu(ContextMenuEvent::Dismissed);
            }
        }

        fn on_context_menu_command(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            command_id: c_int,
            _event_flags: EventFlags,
        ) -> c_int {
            let Some(command) = ContextCommand::from_id(command_id) else {
                return 0;
            };
            let (Some(browser), Some(params)) = (browser, params) else {
                return 1;
            };
            let info = menu_params(params);
            match command {
                // The host's controller owns Inspect (offscreen DevTools); a host page never
                // opens a native DevTools window, whoever chose the command.
                ContextCommand::Inspect if self.shared.host_mode => {}
                ContextCommand::Inspect => {
                    open_dev_tools(browser, Some((params.xcoord(), params.ycoord())));
                }
                ContextCommand::OpenLink => {
                    if let Some(LinkTarget::Web(url)) = context_menu::link_target(&info) {
                        open_external(&url);
                    }
                }
                ContextCommand::CopyLink => {
                    if let Some(LinkTarget::Web(text) | LinkTarget::Other(text)) =
                        context_menu::link_target(&info)
                    {
                        copy_text(&text);
                    }
                }
                ContextCommand::CopyEmail => {
                    if let Some(LinkTarget::Mail(address)) = context_menu::link_target(&info) {
                        copy_text(&address);
                    }
                }
                ContextCommand::OpenImage => open_external(&info.source_url),
                ContextCommand::SaveImage => {
                    if let Some(host) = browser.host() {
                        host.start_download(Some(&CefString::from(info.source_url.as_str())));
                    }
                }
                ContextCommand::CopyImage => {
                    if let Some(host) = browser.host() {
                        let mut callback = CopyImageCallback::new();
                        host.download_image(
                            Some(&CefString::from(info.source_url.as_str())),
                            0,
                            0,
                            0,
                            Some(&mut callback),
                        );
                    }
                }
                ContextCommand::CopyImageAddress => copy_text(&info.source_url),
            }
            1
        }
    }
}

wrap_render_handler! {
    struct ViewRenderHandler {
        shared: Arc<Shared>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut cef::Rect>) {
            let (width, height) = self.shared.size.lock().map(|s| *s).unwrap_or((1, 1));
            if let Some(rect) = rect {
                *rect = cef::Rect {
                    x: 0,
                    y: 0,
                    width: width.max(1),
                    height: height.max(1),
                };
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> c_int {
            let Some(info) = screen_info else {
                return 0;
            };
            let (width, height) = self.shared.size.lock().map(|s| *s).unwrap_or((1, 1));
            let scale = self.shared.scale.lock().map(|s| *s).unwrap_or(1.0);
            info.device_scale_factor = scale;
            info.rect = cef::Rect {
                x: 0,
                y: 0,
                width: width.max(1),
                height: height.max(1),
            };
            info.available_rect = info.rect.clone();
            1
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[cef::Rect]>,
            buffer: *const u8,
            width: c_int,
            height: c_int,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            let Ok(w) = u32::try_from(width) else {
                return;
            };
            let Ok(h) = u32::try_from(height) else {
                return;
            };
            let Some(byte_len) = (w as usize)
                .checked_mul(h as usize)
                .and_then(|px| px.checked_mul(4))
            else {
                return;
            };

            // SAFETY: CEF guarantees `buffer` points to `width * height * 4` valid
            // readable bytes of 32-bit BGRA pixel data for the duration of `on_paint`.
            let src = unsafe { std::slice::from_raw_parts(buffer, byte_len) };

            if self.shared.paint_suppressed.load(Ordering::Acquire) {
                return;
            }
            let painted = self.shared.paints_since_load.fetch_add(1, Ordering::AcqRel);
            if painted < 3 {
                trace(&format!(
                    "on_paint #{} {w}x{h} {}",
                    painted + 1,
                    self.shared.since_load()
                ));
            }

            let next_gen = {
                let Ok(mut frame) = self.shared.frame.lock() else {
                    return;
                };
                // The whole frame, every time: the dirty rectangles are relative to Chromium's last
                // capture, which may not be the last paint (see `frame.rs`).
                frame.paint(src, w, h)
            };

            self.shared
                .frame_generation
                .store(next_gen, Ordering::Release);
            self.shared.notify_frame();
        }
    }
}

/// The parts of CEF's disposition that decide a new tab.
pub(crate) fn popup_disposition(disposition: WindowOpenDisposition) -> crate::popup::Disposition {
    if disposition == WindowOpenDisposition::NEW_FOREGROUND_TAB {
        crate::popup::Disposition::ForegroundTab
    } else if disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB {
        crate::popup::Disposition::BackgroundTab
    } else {
        crate::popup::Disposition::Other
    }
}

/// Hands a decided tab to the host and returns CEF's cancel flag.
pub(crate) fn offer_tab(slot: &OpenTabSlot, decision: crate::popup::Decision) -> c_int {
    if let Some(request) = decision.tab {
        let callback = slot.lock().ok().and_then(|slot| slot.clone());
        if let Some(callback) = callback {
            callback(request);
        }
    }
    c_int::from(decision.cancel)
}

// The runtime is process-wide. CEF keeps its client alive across close_browser(1), even
// after the view and its host signal sink are gone. Count the paired UI-thread callbacks.
static LIVE_BROWSERS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn live_browser_count() -> usize {
    LIVE_BROWSERS.load(Ordering::Relaxed)
}

wrap_life_span_handler! {
    struct ViewLifeSpan {
        shared: Arc<Shared>,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            LIVE_BROWSERS.fetch_add(1, Ordering::Relaxed);
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            LIVE_BROWSERS.fetch_sub(1, Ordering::Relaxed);
        }

        // OSR cannot show native popup windows: a new-tab link goes to the host as a browser
        // tab, and every popup is suppressed.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut c_int>,
        ) -> c_int {
            let url = target_url.map(CefString::to_string).unwrap_or_default();
            let decision = crate::popup::before_popup(
                popup_disposition(target_disposition),
                &url,
                user_gesture == 1,
            );
            offer_tab(&self.shared.on_open_tab, decision)
        }
    }
}

wrap_load_handler! {
    struct ViewLoadHandler {
        shared: Arc<Shared>,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: c_int,
            can_go_back: c_int,
            can_go_forward: c_int,
        ) {
            trace(&format!(
                "cef loading={is_loading} {}",
                self.shared.since_load()
            ));
            self.shared
                .can_go_back
                .store(can_go_back == 1, Ordering::Release);
            self.shared
                .can_go_forward
                .store(can_go_forward == 1, Ordering::Release);
            self.shared.notify_page_state();
        }

        fn on_load_start(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            // A new document of the main frame has begun: its scripts have not run yet.
            let Some(frame) = frame.filter(|f| f.is_main() == 1) else {
                return;
            };
            let url = CefString::from(&frame.url()).to_string();
            trace(&format!("on_load_start {url} {}", self.shared.since_load()));
            // Called once per committed document (never for a same-document navigation): the
            // only place a new document generation begins.
            let committed = self.shared.address.commit(&url);
            let on_commit = self
                .shared
                .on_document_commit
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(on_commit) = on_commit {
                on_commit(committed.generation, &committed.url);
            }
            // Run in the frame's own callback, the earliest the browser process can, so a script
            // reaches the new document ahead of the page's.
            let document_script = self
                .shared
                .on_document_start
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .and_then(|make| make(&url));
            if let Some(script) = document_script {
                frame.execute_java_script(
                    Some(&CefString::from(script.as_str())),
                    Some(&CefString::from("conn://document-start")),
                    0,
                );
            }
            if let Ok(mut error) = self.shared.load_error.lock() {
                *error = None;
            }
            self.shared
                .page_state_generation
                .fetch_add(1, Ordering::AcqRel);
            let callback = self
                .shared
                .on_load_start
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(callback) = callback {
                callback(&url);
            }
        }

        // A main-frame load that fails: `ERR_ABORTED` is a navigation replaced or cancelled (and
        // is not an error to show); anything else is kept for the host to show.
        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let main = frame.as_ref().is_some_and(|f| f.is_main() == 1);
            let code = error_code.get_raw();
            let text = error_text.map(ToString::to_string).unwrap_or_default();
            let url = failed_url.map(ToString::to_string).unwrap_or_default();
            trace(&format!(
                "on_load_error main={main} code={code} ({}) text={text:?} url={url} {}",
                load_error::net_error_name(code),
                self.shared.since_load()
            ));
            let failure = LoadError { url, code, text };
            let callback = self
                .shared
                .on_load_error
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(callback) = callback {
                callback(&failure, main);
            }
            if main && code != load_error::ERR_ABORTED {
                if let Ok(mut error) = self.shared.load_error.lock() {
                    *error = Some(failure);
                }
                self.shared.notify_page_state();
            }
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            http_status_code: c_int,
        ) {
            if !frame.as_ref().is_some_and(|f| f.is_main() == 1) {
                return;
            }
            trace(&format!(
                "on_load_end status={http_status_code} {}",
                self.shared.since_load()
            ));
            self.shared.load_count.fetch_add(1, Ordering::AcqRel);
            let url = frame
                .map(|f| CefString::from(&f.url()).to_string())
                .unwrap_or_default();
            if !url.is_empty() {
                self.shared.address.show(&url);
            }
            let cb = self
                .shared
                .on_load_end
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(callback) = cb {
                callback(&url, http_status_code);
            }
            self.shared.notify_page_state();
        }
    }
}

wrap_display_handler! {
    struct ViewDisplayHandler {
        shared: Arc<Shared>,
    }

    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            if let Ok(mut current) = self.shared.title.lock() {
                *current = title.map(|t| t.to_string()).unwrap_or_default();
            }
            self.shared.notify_page_state();
        }

        // The page declares its icons; the browser fetches the first one over HTTPS (or reads a
        // `data:` image) and reports it as PNG. Nothing about the page leaves the browser process
        // but its own icon.
        fn on_favicon_urlchange(
            &self,
            browser: Option<&mut Browser>,
            icon_urls: Option<&mut CefStringList>,
        ) {
            let Some(host) = browser.and_then(|browser| browser.host()) else {
                return;
            };
            let urls: Vec<String> = icon_urls.map(read_cef_string_list).unwrap_or_default();
            let Some(url) = urls
                .into_iter()
                .find(|url| url.starts_with("https://") || url.starts_with("data:image/"))
            else {
                trace("favicon: no https or data: icon declared");
                return;
            };
            trace("favicon declared");
            // Bound to the document that declares it: the committed one, never a requested URL
            // that has not committed yet.
            let document = self.shared.address.committed();
            let mut callback = FaviconDownload::new(self.shared.clone(), document);
            host.download_image(
                Some(&CefString::from(url.as_str())),
                1,
                64,
                0,
                Some(&mut callback),
            );
        }

        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if !frame.is_some_and(|f| f.is_main() == 1) {
                return;
            }
            let url = url.map(|u| u.to_string()).unwrap_or_default();
            // A load's commit, or a same-document change: no new document (`on_load_start`).
            self.shared.address.show(&url);
            trace(&format!("address changed {}", self.shared.since_load()));
            let callback = self
                .shared
                .on_address_change
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(callback) = callback {
                callback(&url);
            }
            let of_document = self
                .shared
                .on_document_address_change
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(of_document) = of_document {
                // Labelled with the document committed when it was shown: a cross-document load
                // shows its URL before its own commit, so it names the previous document, and the
                // receiver decides what to trust.
                of_document(self.shared.address.committed().generation, &url);
            }
            self.shared.notify_page_state();
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: *mut u8,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> c_int {
            let next = cursor_to_u8(cef_cursor_to_kind(type_));
            let prev = self.shared.cursor.swap(next, Ordering::AcqRel);
            if prev != next {
                self.shared.notify_frame();
            }
            1
        }

        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            level: LogSeverity,
            message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: c_int,
        ) -> c_int {
            let Some(msg) = message.map(|m| m.to_string()) else {
                return 0;
            };
            if self.shared.host_signals.lock().is_ok_and(|slot| slot.is_some()) {
                let level = match level.get_raw() {
                    0 | 1 => crate::host_page::ConsoleSeverity::Debug,
                    3 => crate::host_page::ConsoleSeverity::Warning,
                    4 | 5 => crate::host_page::ConsoleSeverity::Error,
                    _ => crate::host_page::ConsoleSeverity::Info,
                };
                self.shared.host_signal(crate::host_page::HostSignal::Console {
                    level,
                    message: msg,
                });
                return 1;
            }
            let cb = self
                .shared
                .on_console_message
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            if let Some(callback) = cb
                && callback(&msg)
            {
                return 1;
            }
            0
        }
    }
}

/// Logs a browser step; see [`crate::trace`].
pub(crate) fn trace(what: &str) {
    crate::trace::trace("conn-web", what);
}
