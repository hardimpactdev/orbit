//! The browser↔renderer contract of pages the persistent CEF host owns (`conn-cef-host`).
//!
//! A host page's browser is created with an `extra_info` dictionary naming its **arm file**
//! ([`EXTRA_ARM_PATH`]). Only such browsers are instrumented in the renderer; every other
//! browser (Commander's in-process views) is left exactly as before.
//!
//! - **Document start.** Before a main-frame document exists, the host writes the page's arm
//!   file: the [`ArmedDocument`] the next document becomes (its registry `DocumentId` and the
//!   document-start scripts with fresh host-minted tokens already substituted). When the renderer
//!   creates the main-world V8 context of a new main-frame document (before any page script
//!   runs), it **claims** the file with an atomic `rename`, runs the scripts that match the
//!   document's URL ([`script_matches`]), and reports [`RendererMessage::Bound`] with the context's
//!   nonce. A file reaches at most one document, even across a cross-origin renderer swap (the
//!   new process reads the same path). A document that finds no arm runs no script and is bound
//!   without an id; the host then mints one with no tokens.
//! - **ExecuteJs.** [`BrowserMessage::Execute`] names the context nonce and origin it was
//!   accepted for. The renderer checks both against the frame's live main-world context
//!   immediately before a synchronous evaluation, so a script never reaches a replacement
//!   document, and answers [`RendererMessage::Result`].
//! - **Isolated worlds.** Each document gets a random seal that never enters the main world. The
//!   renderer defines it read-only on the global of every *other* world created in that
//!   document; the host's isolated-world evaluation (CDP `Page.createIsolatedWorld` +
//!   `Runtime.evaluate`) runs the controller's script only behind [`sealed_isolated_source`], so
//!   a context that is the main world, or belongs to another document, refuses to run it.
//!
//! A host page's **DevTools companion** is a browser created with [`EXTRA_DEVTOOLS_FRONTEND`]
//! instead of an arm file. It loads [`DEVTOOLS_FRONTEND_URL`] offscreen; its renderer installs
//! [`DEVTOOLS_BRIDGE_SOURCE`] in that main frame before the frontend's own scripts run, so the
//! frontend's `InspectorFrontendHost.sendMessageToBackend` reaches the browser process as a
//! [`DEVTOOLS_MESSAGE_NAME`] message instead of the embedder, and the browser answers through
//! `DevToolsAPI.dispatchMessage` (`crate::devtools`). Both directions are refused for any other
//! browser, frame or URL ([`is_devtools_frontend_url`]).
//!
//! - **Documents without a response.** A host page made with a network policy also carries the
//!   policy's document Content-Security-Policy ([`EXTRA_INERT_CSP`]). An `about:blank` or
//!   `about:srcdoc` main-frame document has no HTTP response for the view's filter to put the
//!   policy into, so the renderer adds it itself ([`inert_csp_source`]) as the head's first
//!   `<meta>`, before the controller's document-start scripts and the page's own. The host keeps
//!   the current policy in the arm's sidecar file ([`write_inert_csp`]), which wins over the one
//!   the browser was made with, so a panel mounted later carries its new policy.
//!
//! Everything here is plain data; the CEF glue lives in `mac/renderer.rs` and `mac/view.rs`.

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// `extra_info` key carrying the arm file's absolute path.
pub const EXTRA_ARM_PATH: &str = "conn.host.arm";
/// Name of every host process message; the payload is one JSON string argument.
pub const MESSAGE_NAME: &str = "conn.host";
/// Global the renderer defines in isolated worlds of a host document.
pub const SEAL_GLOBAL: &str = "__connWorldSeal";
/// Script URL shown for document-start scripts.
pub const DOCUMENT_START_URL: &str = "conn://document-start";
/// Script URL shown for `ExecuteJs` scripts.
pub const EXECUTE_URL: &str = "conn://execute";
/// Prefix of the exception a seal check throws.
pub const SEAL_ERROR: &str = "conn-host-seal";
/// `extra_info` key carrying a policy view's document Content-Security-Policy, for documents
/// without a response (`about:blank`, `about:srcdoc`).
pub const EXTRA_INERT_CSP: &str = "conn.host.inert-csp";
/// `extra_info` key marking a DevTools companion browser (its value is ignored).
pub const EXTRA_DEVTOOLS_FRONTEND: &str = "conn.host.devtools";
/// Name of the DevTools bridge's process messages; the payload is one string argument holding
/// one CDP envelope.
pub const DEVTOOLS_MESSAGE_NAME: &str = "conn.devtools";
/// Process message the browser sends a frame's renderer as an input fence; its one argument is
/// the fence's number as decimal text.
pub const SEAL_FENCE_NAME: &str = "conn.seal_fence";
/// The renderer's answer to [`SEAL_FENCE_NAME`], sent once it has handled everything the
/// browser sent it before the fence; it carries the same number.
pub const SEAL_FENCE_ACK_NAME: &str = "conn.seal_fence_ack";
/// The frontend a DevTools companion loads: Chromium's bundled DevTools, from the pinned CEF's
/// own resources.
pub const DEVTOOLS_FRONTEND_URL: &str = "devtools://devtools/bundled/devtools_app.html";

/// Whether `url` is the bundled DevTools frontend (any query or fragment): the only document the
/// DevTools bridge serves.
#[must_use]
pub fn is_devtools_frontend_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        u.scheme() == "devtools"
            && u.host_str() == Some("devtools")
            && u.port().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && u.path() == "/bundled/devtools_app.html"
    })
}

/// Installed by the renderer in a DevTools companion's frontend document before any of its
/// scripts run: a function of the native `send` that routes the frontend's protocol messages to
/// the browser process. Whenever the embedder's `InspectorFrontendHost` appears (now, or when
/// it is assigned later), its `sendMessageToBackend` becomes a fixed, non-configurable function
/// that hands the message to `send`; replies and events come back through the embedder's
/// `DevToolsAPI.dispatchMessage`.
pub const DEVTOOLS_BRIDGE_SOURCE: &str = r"(function (send) {
  'use strict';
  const own = (host) => {
    if (host !== null && (typeof host === 'object' || typeof host === 'function')) {
      try {
        Object.defineProperty(host, 'sendMessageToBackend', {
          value: function sendMessageToBackend(message) { send(String(message)); },
          writable: false, enumerable: false, configurable: false,
        });
      } catch (_) {}
    }
    return host;
  };
  const existing = Object.getOwnPropertyDescriptor(globalThis, 'InspectorFrontendHost');
  if (existing && 'value' in existing) {
    own(existing.value);
    return true;
  }
  let current;
  Object.defineProperty(globalThis, 'InspectorFrontendHost', {
    configurable: true,
    enumerable: true,
    get() { return current; },
    set(value) { current = own(value); },
  });
  return true;
})";

/// The next main-frame document of a page, as the host arms it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedDocument {
    /// The registry's `DocumentId` for that document.
    pub document: u64,
    /// Main-world document-start scripts, tokens already substituted.
    pub scripts: Vec<ArmedScript>,
}

/// One document-start script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmedScript {
    /// The template id.
    pub id: String,
    /// The source, run before any page script.
    pub source: String,
    /// The documents it runs in.
    pub origins: conn_web_proto::ScriptOrigins,
}

/// A credential on its way to the renderer. Its `Debug` output never shows it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RendererSecret(String);

impl RendererSecret {
    /// Wraps `value`.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The credential. The renderer hands it to V8 only as a string value, never as source.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RendererSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Which credential [`BrowserMessage::FillCredential`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillField {
    /// A user name: `text`, `email` or `tel` inputs.
    Username,
    /// A password: `password` inputs only.
    Password,
    /// A one-time code: `text`, `tel`, `number` or `password` inputs.
    Otp,
}

impl FillField {
    /// The name the renderer's fill function takes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Username => "username",
            Self::Password => "password",
            Self::Otp => "otp",
        }
    }
}

/// Which input [`BrowserMessage::FillCredential`] writes into.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FillTarget {
    /// The main document's first match of a CSS selector.
    Selector {
        /// The selector.
        css: String,
    },
    /// The one qualifying input of the main document and its open shadow roots.
    Auto {
        /// The focused input wins when it qualifies.
        prefer_focused: bool,
    },
}

/// What the renderer's fill reports. Never a script exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillOutcome {
    /// Written and read back.
    Filled,
    /// The live document is not the one named; nothing was written.
    DocumentChanged,
    /// The URL or security origin is not the one named; nothing was written.
    OriginMismatch,
    /// No input matched; nothing was written.
    FieldNotFound,
    /// The input cannot take the field; nothing was written.
    IncompatibleField,
    /// Writing failed part way, or the document lock could not be set.
    InsertFailed,
}

impl FillOutcome {
    /// The outcome the renderer's fill function reported as `code`.
    #[must_use]
    pub fn from_code(code: &str) -> Self {
        match code {
            "filled" => Self::Filled,
            "origin_mismatch" => Self::OriginMismatch,
            "field_not_found" => Self::FieldNotFound,
            "incompatible_field" => Self::IncompatibleField,
            _ => Self::InsertFailed,
        }
    }

    /// Whether nothing reached the page: the fill failed before the credential was written.
    #[must_use]
    pub fn before_exposure(self) -> bool {
        matches!(
            self,
            Self::DocumentChanged
                | Self::OriginMismatch
                | Self::FieldNotFound
                | Self::IncompatibleField
        )
    }
}

/// Compiled in each host document's main world when its context is created, before any page or
/// document-start script: captures the native DOM accessors the fill needs and returns the fill
/// function, which uses nothing else. Page scripts that run later cannot replace what it calls,
/// and never see the function or its arguments. It takes `(value, field, selector, preferFocused,
/// lock, expectedOrigin)`, with `selector` `null` for automatic targeting, and returns one of
/// `filled`, `origin_mismatch`, `field_not_found`, `incompatible_field` or `insert_failed`; it
/// never throws. It avoids iterators, spreads and prototype lookups on objects it did not make.
pub const CREDENTIAL_FILL_SOURCE: &str = r"(() => {
  'use strict';
  const apply = Reflect.apply;
  const gopd = Object.getOwnPropertyDescriptor;
  const defineProperty = Object.defineProperty;
  const create = Object.create;
  const hasOwn = Object.hasOwn;
  const accessor = (target, key, which) => {
    const d = target ? gopd(target, key) : undefined;
    return d ? d[which] : undefined;
  };
  const win = globalThis;
  const doc = document;
  const originGet = accessor(win, 'origin', 'get') || accessor(Window.prototype, 'origin', 'get');
  const querySelector = Document.prototype.querySelector;
  const allInDocument = Document.prototype.querySelectorAll;
  const allInFragment = DocumentFragment.prototype.querySelectorAll;
  const listLength = accessor(NodeList.prototype, 'length', 'get');
  const listItem = NodeList.prototype.item;
  const activeInDocument = accessor(Document.prototype, 'activeElement', 'get');
  const activeInShadow = accessor(ShadowRoot.prototype, 'activeElement', 'get');
  const shadowRootGet = accessor(Element.prototype, 'shadowRoot', 'get');
  const isConnectedGet = accessor(Node.prototype, 'isConnected', 'get');
  const ownerDocumentGet = accessor(Node.prototype, 'ownerDocument', 'get');
  const typeGet = accessor(HTMLInputElement.prototype, 'type', 'get');
  const disabledGet = accessor(HTMLInputElement.prototype, 'disabled', 'get');
  const readOnlyGet = accessor(HTMLInputElement.prototype, 'readOnly', 'get');
  const autocompleteGet = accessor(HTMLInputElement.prototype, 'autocomplete', 'get');
  const valueGet = accessor(HTMLInputElement.prototype, 'value', 'get');
  const valueSet = accessor(HTMLInputElement.prototype, 'value', 'set');
  const clientRects = Element.prototype.getClientRects;
  const rectsLength = accessor(DOMRectList.prototype, 'length', 'get');
  const rectsItem = DOMRectList.prototype.item;
  const rectWidth = accessor(DOMRectReadOnly.prototype, 'width', 'get');
  const rectHeight = accessor(DOMRectReadOnly.prototype, 'height', 'get');
  const computedStyle = win.getComputedStyle;
  const propertyValue = CSSStyleDeclaration.prototype.getPropertyValue;
  const focus = HTMLElement.prototype.focus;
  const select = HTMLInputElement.prototype.select;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const InputEventOf = InputEvent;
  const EventOf = Event;
  const filledMark = Symbol.for('t3code.credentialFilled');
  const LOCK = '__t3codeCredentialLocked';
  const MAX_SHADOW_ROOTS = 64;

  const isInput = (el) => {
    if (el === null || typeof el !== 'object') { return false; }
    try { apply(typeGet, el, []); return true; } catch (_) { return false; }
  };
  const fits = (type, field) => {
    if (field === 'password') { return type === 'password'; }
    if (field === 'username') { return type === 'text' || type === 'email' || type === 'tel'; }
    return type === 'text' || type === 'tel' || type === 'number' || type === 'password';
  };
  const hinted = (el, field) => {
    const hint = apply(autocompleteGet, el, []);
    if (field === 'username') { return hint === 'username' || hint === 'email'; }
    if (field === 'password') { return hint === 'current-password' || hint === 'new-password'; }
    return hint === 'one-time-code';
  };
  const visible = (el) => {
    const rects = apply(clientRects, el, []);
    if (apply(rectsLength, rects, []) < 1) { return false; }
    const rect = apply(rectsItem, rects, [0]);
    if (!(apply(rectWidth, rect, []) > 0 && apply(rectHeight, rect, []) > 0)) { return false; }
    const style = apply(computedStyle, win, [el]);
    return apply(propertyValue, style, ['visibility']) === 'visible'
      && apply(propertyValue, style, ['display']) !== 'none';
  };
  // null when `el` can take `field`, else the outcome code.
  const check = (el, field) => {
    if (!isInput(el)) { return 'incompatible_field'; }
    if (apply(isConnectedGet, el, []) !== true) { return 'field_not_found'; }
    if (apply(ownerDocumentGet, el, []) !== doc) { return 'field_not_found'; }
    if (!fits(apply(typeGet, el, []), field)) { return 'incompatible_field'; }
    if (apply(disabledGet, el, []) || apply(readOnlyGet, el, [])) { return 'incompatible_field'; }
    if (!visible(el)) { return 'incompatible_field'; }
    return null;
  };
  const focused = () => {
    let active = apply(activeInDocument, doc, []);
    for (let depth = 0; depth < MAX_SHADOW_ROOTS && active; depth += 1) {
      const root = apply(shadowRootGet, active, []);
      if (!root) { break; }
      const inner = apply(activeInShadow, root, []);
      if (!inner) { break; }
      active = inner;
    }
    return active;
  };
  const automatic = (field, preferFocused) => {
    if (preferFocused) {
      const active = focused();
      if (isInput(active) && check(active, field) === null) { return active; }
    }
    const roots = [doc];
    const found = [];
    for (let r = 0; r < roots.length; r += 1) {
      const root = roots[r];
      const all = apply(root === doc ? allInDocument : allInFragment, root, ['*']);
      const count = apply(listLength, all, []);
      for (let i = 0; i < count; i += 1) {
        const el = apply(listItem, all, [i]);
        const shadow = apply(shadowRootGet, el, []);
        if (shadow && roots.length <= MAX_SHADOW_ROOTS) { roots[roots.length] = shadow; }
        if (isInput(el) && check(el, field) === null) { found[found.length] = el; }
      }
    }
    if (found.length === 1) { return found[0]; }
    let pick = null;
    let picks = 0;
    for (let i = 0; i < found.length; i += 1) {
      if (hinted(found[i], field)) { pick = found[i]; picks += 1; }
    }
    return picks === 1 ? pick : null;
  };
  const lockDocument = () => {
    const desc = create(null);
    desc.value = true;
    desc.writable = false;
    desc.configurable = false;
    desc.enumerable = false;
    try { defineProperty(win, LOCK, desc); } catch (_) {}
    // Own fields only: a page may have put `value` or `writable` getters on Object.prototype.
    const now = gopd(win, LOCK);
    return !!now && hasOwn(now, 'value') && hasOwn(now, 'writable')
      && now.value === true && now.writable === false && now.configurable === false;
  };

  return function fill(value, field, selector, preferFocused, lock, expectedOrigin) {
    try {
      let origin;
      try { origin = apply(originGet, win, []); } catch (_) { return 'origin_mismatch'; }
      if (typeof origin !== 'string' || origin === 'null' || origin !== expectedOrigin) {
        return 'origin_mismatch';
      }
      let el;
      if (selector === null) {
        el = automatic(field, preferFocused);
        if (el === null) { return 'field_not_found'; }
      } else {
        try { el = apply(querySelector, doc, [selector]); } catch (_) { return 'field_not_found'; }
        if (el === null) { return 'field_not_found'; }
      }
      const first = check(el, field);
      if (first !== null) { return first; }
      apply(focus, el, []);
      apply(select, el, []);
      // Focus handlers are page code: everything they could have changed is checked again.
      const again = check(el, field);
      if (again !== null) { return again; }
      if (lock && !lockDocument()) { return 'insert_failed'; }
      apply(valueSet, el, [value]);
      if (apply(valueGet, el, []) !== value) { return 'insert_failed'; }
      if (field !== 'username') {
        const mark = create(null);
        mark.value = true;
        mark.configurable = true;
        defineProperty(el, filledMark, mark);
      }
      const inputInit = create(null);
      inputInit.bubbles = true;
      inputInit.inputType = 'insertText';
      const changeInit = create(null);
      changeInit.bubbles = true;
      apply(dispatch, el, [new InputEventOf('input', inputInit)]);
      apply(dispatch, el, [new EventOf('change', changeInit)]);
      return 'filled';
    } catch (_) {
      return 'insert_failed';
    }
  };
})()";

/// What the browser process asks a host renderer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrowserMessage {
    /// Runs `source` in the main world of the document bound as `nonce`.
    Execute {
        /// Correlates the answer.
        ticket: u64,
        /// The context nonce the request was accepted for.
        nonce: String,
        /// The origin that document must still have.
        origin: String,
        /// The script; its completion value is the result.
        source: String,
    },
    /// Writes one credential into the document bound as `nonce`, in one task of the renderer
    /// (see `mac/renderer.rs`).
    FillCredential {
        /// Correlates the answer.
        ticket: u64,
        /// The context nonce the request was accepted for.
        nonce: String,
        /// The origin that document's URL and security origin must both have.
        origin: String,
        /// Which credential.
        field: FillField,
        /// Which input.
        target: FillTarget,
        /// The credential.
        value: RendererSecret,
        /// Make `window.__t3codeCredentialLocked` a fixed `true` before writing.
        lock: bool,
    },
}

/// What a host renderer tells the browser process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RendererMessage {
    /// A new main-frame document's main-world context exists and its document-start scripts ran.
    Bound {
        /// Random per-context nonce.
        nonce: String,
        /// The armed `DocumentId` this document claimed, if it found an arm.
        document: Option<u64>,
        /// The document's URL.
        url: String,
        /// Its serialized origin.
        origin: String,
        /// Ids of the armed scripts that ran (matching origin, no exception).
        injected: Vec<String>,
        /// The document's isolated-world seal.
        seal: String,
        /// The renderer process the document lives in.
        pid: u32,
    },
    /// A new main-frame document committed but could not be bound (no randomness, or its policy
    /// could not be placed): it never reports [`Self::Bound`].
    BindFailed {
        /// The document's URL.
        url: String,
    },
    /// That context was released (navigation, frame detach or renderer shutdown).
    Released {
        /// The nonce it was bound with.
        nonce: String,
    },
    /// The answer to [`BrowserMessage::Execute`].
    Result {
        /// The request's ticket.
        ticket: u64,
        /// What happened.
        outcome: RendererOutcome,
    },
    /// The answer to [`BrowserMessage::FillCredential`].
    FillResult {
        /// The request's ticket.
        ticket: u64,
        /// The nonce of the document it ran against.
        nonce: String,
        /// What happened.
        outcome: FillOutcome,
    },
}

/// The outcome of [`BrowserMessage::Execute`] in the renderer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RendererOutcome {
    /// The script completed; `json` is its JSON-serialized completion value.
    Value {
        /// The value.
        json: String,
    },
    /// The script threw.
    Exception {
        /// The message.
        message: String,
    },
    /// The frame's live main-world context is not the one named; nothing ran.
    DocumentChanged,
    /// The document's origin is not the one named; nothing ran.
    OriginMismatch {
        /// The actual origin.
        actual: String,
    },
}

/// How a page's renderer process ended (`cef_termination_status_t`), as a label only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RendererTermination {
    /// A non-zero exit status.
    Abnormal,
    /// `SIGKILL` or a task manager kill.
    Killed,
    /// A crash (segmentation fault and the like).
    Crashed,
    /// Out of memory.
    OutOfMemory,
    /// The process never launched.
    LaunchFailed,
    /// The operating system ended it for a code integrity failure.
    IntegrityFailure,
    /// A value this build does not know.
    Other(u32),
}

impl RendererTermination {
    /// The status for CEF's raw `cef_termination_status_t` value.
    #[must_use]
    pub fn from_raw(raw: u32) -> Self {
        match raw {
            0 => Self::Abnormal,
            1 => Self::Killed,
            2 => Self::Crashed,
            3 => Self::OutOfMemory,
            4 => Self::LaunchFailed,
            5 => Self::IntegrityFailure,
            other => Self::Other(other),
        }
    }

    /// A short label for logs.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Abnormal => "abnormal_termination",
            Self::Killed => "killed",
            Self::Crashed => "crashed",
            Self::OutOfMemory => "out_of_memory",
            Self::LaunchFailed => "launch_failed",
            Self::IntegrityFailure => "integrity_failure",
            Self::Other(_) => "other",
        }
    }
}

/// A console message's severity, as Chromium reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleSeverity {
    /// Verbose / `console.debug`.
    Debug,
    /// `console.log` / `console.info`.
    Info,
    /// `console.warn`.
    Warning,
    /// `console.error` and uncaught exceptions.
    Error,
}

/// What a host page's browser-side hooks report, on CEF's UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostSignal {
    /// A message from the page's renderer.
    Renderer(RendererMessage),
    /// A frame's renderer answered the input fence `fence` (see [`SEAL_FENCE_NAME`]).
    SealFenceAck {
        /// The fence's number.
        fence: u64,
    },
    /// The page's renderer process died.
    RendererGone {
        /// How it ended (`cef_termination_status_t`).
        status: RendererTermination,
    },
    /// A console message.
    Console {
        /// Its severity.
        level: ConsoleSeverity,
        /// Its text.
        message: String,
    },
    /// The page opened a JavaScript dialog (`alert`, `confirm`, `prompt` or `beforeunload`).
    /// No native dialog is shown: the view holds CEF's callback under `id` until
    /// [`crate::BrowserView::answer_host_dialog`] answers it, or CEF dismisses it
    /// ([`HostSignal::DialogsReset`]).
    Dialog {
        /// The view's id for the dialog, unique within the process.
        id: u64,
        /// What kind of dialog.
        kind: conn_web_proto::DialogKind,
    },
    /// CEF dismissed the page's open dialogs itself (a navigation or a closing page): their
    /// callbacks are released and answering them does nothing.
    DialogsReset {
        /// The dismissed dialogs.
        ids: Vec<u64>,
    },
    /// The page opened a right-click menu. No native menu is shown: the view holds CEF's menu
    /// callback under `id` until [`crate::BrowserView::answer_host_menu`] answers it once (or
    /// it is cancelled), or CEF dismisses it ([`HostSignal::ContextMenuDismissed`]). The view
    /// never runs Inspect itself.
    ContextMenu {
        /// The view's id for the menu, unique within the process.
        id: u64,
        /// Where the right-click landed, in view coordinates (logical points).
        x: i32,
        /// Where the right-click landed, in view coordinates (logical points).
        y: i32,
        /// The rows to show.
        entries: Vec<conn_web_proto::ContextMenuEntry>,
    },
    /// CEF dismissed a held menu itself (a navigation or a closing page): its callback is
    /// released and answering it does nothing.
    ContextMenuDismissed {
        /// The menu.
        id: u64,
    },
    /// The page opened a file picker (`<input type="file">`, a File System Access picker), or a
    /// download asks where to save (mode [`conn_web_proto::PickerMode::Save`]). No native panel is
    /// shown: the view holds CEF's callback under `id` until
    /// [`crate::BrowserView::answer_host_picker`] answers it.
    Picker {
        /// The view's id for the picker, unique within the process.
        id: u64,
        /// What may be picked.
        mode: conn_web_proto::PickerMode,
        /// Accepted MIME types or extensions.
        accept_types: Vec<String>,
        /// The suggested name, for a save picker.
        default_name: Option<String>,
    },
}

/// Where a host page's [`HostSignal`]s go.
pub type HostSignalSink = std::sync::Arc<dyn Fn(HostSignal) + Send + Sync>;

/// The serialized origin of `url` (`null` for opaque origins and unparsable URLs).
#[must_use]
pub fn origin_of(url: &str) -> String {
    url::Url::parse(url).map_or_else(|_| "null".to_owned(), |u| u.origin().ascii_serialization())
}

/// 16 random bytes from `/dev/urandom` as lowercase hex.
#[must_use]
pub fn random_hex() -> Option<String> {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Writes `armed` to `path` atomically (a private temporary file renamed over it), so a renderer
/// claims either the whole old arm or the whole new one.
///
/// # Errors
///
/// The file system's.
pub fn write_arm(path: &Path, armed: &ArmedDocument) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(armed).map_err(std::io::Error::other)?;
    let tmp = sibling(path, &format!("tmp-{}", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_data()?;
    }
    std::fs::rename(&tmp, path)
}

/// Removes `path`'s arm, if any.
pub fn disarm(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Claims the arm at `path` for the context `nonce`: renames it out of the way (only one claimer
/// can win), reads it and deletes it. `None` when there is no arm or it is unreadable.
#[must_use]
pub fn claim_arm(path: &Path, nonce: &str) -> Option<ArmedDocument> {
    let claimed = sibling(path, &format!("claimed-{nonce}"));
    std::fs::rename(path, &claimed).ok()?;
    let bytes = std::fs::read(&claimed);
    let _ = std::fs::remove_file(&claimed);
    serde_json::from_slice(&bytes.ok()?).ok()
}

/// The document Content-Security-Policy a view adds for `policy`: the policy's own, then
/// `worker-src blob:`.
#[must_use]
pub fn document_csp(policy: &dyn crate::RequestPolicy) -> String {
    crate::request_policy::document_csp(policy)
}

/// The document Content-Security-Policy of a policy whose own is `own`: `own`, then
/// `worker-src blob:`, as [`document_csp`].
#[must_use]
pub fn csp_with_worker_src(own: &str) -> String {
    crate::request_policy::with_worker_src(Some(own.to_owned()))
}

/// Records `csp` as the current document policy of the page whose arm file is `arm`, for its
/// documents without a response; atomic, as [`write_arm`].
///
/// # Errors
///
/// The file system's.
pub fn write_inert_csp(arm: &Path, csp: &str) -> std::io::Result<()> {
    let path = sibling(arm, "csp");
    let tmp = sibling(arm, &format!("csp-tmp-{}", std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(csp.as_bytes())?;
        file.sync_data()?;
    }
    std::fs::rename(&tmp, path)
}

/// The document policy [`write_inert_csp`] recorded for `arm`, if any.
#[must_use]
pub fn read_inert_csp(arm: &Path) -> Option<String> {
    std::fs::read_to_string(sibling(arm, "csp"))
        .ok()
        .filter(|csp| !csp.trim().is_empty())
}

/// Removes what [`write_inert_csp`] recorded for `arm`.
pub fn clear_inert_csp(arm: &Path) {
    let _ = std::fs::remove_file(sibling(arm, "csp"));
}

/// Whether a main-frame document at `url` has no response a view could add its policy to.
#[must_use]
pub fn is_inert_document_url(url: &str) -> bool {
    url::Url::parse(url.trim())
        .is_ok_and(|url| url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc"))
}

/// The script that puts `csp` into the document as the head's first
/// `<meta http-equiv="Content-Security-Policy">`. A document still being parsed has no head when
/// its context is made; then a mutation observer adds the policy the moment the parser makes the
/// head, in the same task, before any later script runs. It evaluates to `true` once the policy
/// is in place or armed.
#[must_use]
pub fn inert_csp_source(csp: &str) -> String {
    let csp = serde_json::to_string(csp).unwrap_or_else(|_| "\"connect-src 'none'\"".to_owned());
    format!(
        r#"(() => {{
  const doc = document;
  const place = () => {{
    const head = doc.head;
    if (!head) {{ return false; }}
    const meta = doc.createElement('meta');
    meta.httpEquiv = 'Content-Security-Policy';
    meta.content = {csp};
    head.insertBefore(meta, head.firstChild);
    return true;
  }};
  if (place()) {{ return true; }}
  const observer = new MutationObserver(() => {{
    if (place()) {{ observer.disconnect(); }}
  }});
  observer.observe(doc, {{ childList: true, subtree: true }});
  return true;
}})()"#
    )
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// The scripts of `armed` that run in the main-frame document at `url`.
pub fn scripts_for<'a>(
    armed: &'a ArmedDocument,
    url: &'a str,
) -> impl Iterator<Item = &'a ArmedScript> + 'a {
    armed
        .scripts
        .iter()
        .filter(move |script| script_matches(&script.origins, url))
}

/// Whether a script for `origins` runs in the document at `url`: an exact origin list matches
/// the document's serialized origin, and [`conn_web_proto::ScriptOrigins::AnyHttps`] matches
/// only an [`is_https_document`]. The renderer and the host's stub backend both decide here.
#[must_use]
pub fn script_matches(origins: &conn_web_proto::ScriptOrigins, url: &str) -> bool {
    match origins {
        conn_web_proto::ScriptOrigins::Exact { origins } => origins.contains(&origin_of(url)),
        conn_web_proto::ScriptOrigins::AnyHttps => is_https_document(url),
    }
}

/// Whether `url` itself is an `https` URL with a host, no userinfo and a tuple origin. Only the
/// URL's own scheme counts, never its serialized origin: `blob:https://...` (whose origin is
/// `https://...`), `data:`, `about:blank` and `http:` documents are not `https` documents.
#[must_use]
pub fn is_https_document(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host().is_some()
        && url.origin().is_tuple()
}

/// Wraps `source` for an isolated world: it runs only where [`SEAL_GLOBAL`] is the read-only,
/// non-configurable own property `seal`, which the renderer defines only in non-main worlds of
/// the document it bound with that seal. Anywhere else it throws [`SEAL_ERROR`] before `source`
/// is even parsed.
#[must_use]
pub fn sealed_isolated_source(seal: &str, source: &str) -> String {
    let seal = serde_json::Value::String(seal.to_owned()).to_string();
    let global = serde_json::Value::String(SEAL_GLOBAL.to_owned()).to_string();
    let error = serde_json::Value::String(SEAL_ERROR.to_owned()).to_string();
    let source = serde_json::Value::String(source.to_owned()).to_string();
    format!(
        "(() => {{ const d = Object.getOwnPropertyDescriptor(globalThis, {global}); \
         if (!d || d.value !== {seal} || d.writable || d.configurable) {{ throw new Error({error}); }} \
         return (0, eval)({source}); }})()"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed() -> ArmedDocument {
        ArmedDocument {
            document: 7,
            scripts: vec![
                ArmedScript {
                    id: "a".into(),
                    source: "window.a = 1".into(),
                    origins: exact("https://a.test"),
                },
                ArmedScript {
                    id: "b".into(),
                    source: "window.b = 1".into(),
                    origins: exact("https://b.test"),
                },
                ArmedScript {
                    id: "any".into(),
                    source: "window.any = 1".into(),
                    origins: conn_web_proto::ScriptOrigins::AnyHttps,
                },
            ],
        }
    }

    fn exact(origin: &str) -> conn_web_proto::ScriptOrigins {
        conn_web_proto::ScriptOrigins::Exact {
            origins: vec![origin.into()],
        }
    }

    #[test]
    fn a_policy_pages_inert_documents_read_its_current_csp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let arm = dir.path().join("page-1.arm");
        assert_eq!(read_inert_csp(&arm), None);
        write_inert_csp(&arm, "connect-src 'none'; worker-src blob:").expect("write");
        assert_eq!(
            read_inert_csp(&arm).as_deref(),
            Some("connect-src 'none'; worker-src blob:")
        );
        write_inert_csp(&arm, &csp_with_worker_src("connect-src https://a.test")).expect("write");
        assert_eq!(
            read_inert_csp(&arm).as_deref(),
            Some("connect-src https://a.test; worker-src blob:"),
            "a mount replaces it whole"
        );
        clear_inert_csp(&arm);
        assert_eq!(read_inert_csp(&arm), None);
        for (url, inert) in [
            ("about:blank", true),
            ("about:srcdoc", true),
            ("about:blank#x", true),
            ("about:version", false),
            ("https://a.test/", false),
            ("data:text/html,x", false),
        ] {
            assert_eq!(is_inert_document_url(url), inert, "{url}");
        }
        let source = inert_csp_source("connect-src 'none'\"</script>");
        assert!(
            source.contains(r#"meta.content = "connect-src 'none'\"</script>";"#),
            "the policy is a JSON string literal: {source}"
        );
        assert!(
            source.contains("MutationObserver"),
            "armed for a head still to come"
        );
    }

    #[test]
    fn an_arm_is_claimed_exactly_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("page-1.arm");
        write_arm(&path, &armed()).expect("write");
        assert_eq!(claim_arm(&path, "n1"), Some(armed()));
        assert_eq!(
            claim_arm(&path, "n2"),
            None,
            "a second claimer finds nothing"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("dir").count(),
            0,
            "claiming leaves no file behind"
        );
    }

    #[test]
    fn rewriting_an_arm_replaces_it_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("page-1.arm");
        write_arm(&path, &armed()).expect("write");
        let next = ArmedDocument {
            document: 8,
            scripts: Vec::new(),
        };
        write_arm(&path, &next).expect("rewrite");
        assert_eq!(claim_arm(&path, "n"), Some(next));
        disarm(&path);
    }

    #[test]
    fn scripts_match_origins_exactly() {
        let armed = armed();
        let ids =
            |url: &str| -> Vec<String> { scripts_for(&armed, url).map(|s| s.id.clone()).collect() };
        assert_eq!(ids("https://a.test/x"), ["a", "any"]);
        assert_eq!(ids("https://a.test.evil/"), ["any"]);
        assert!(ids("null").is_empty());
        assert!(ids("http://a.test/").is_empty());
    }

    #[test]
    fn any_https_matches_only_https_documents_without_userinfo() {
        let any = conn_web_proto::ScriptOrigins::AnyHttps;
        for url in [
            "https://example.com",
            "https://example.com/",
            "https://example.com:8443/a?b#c",
            "https://127.0.0.1/",
            "https://[::1]:4443/",
        ] {
            assert!(script_matches(&any, url), "{url}");
            assert!(is_https_document(url), "{url}");
        }
        for url in [
            "http://example.com/",
            "http://127.0.0.1:8080/",
            "blob:https://example.com/0b6b7d1e-5b1c-4f43-9d2a-6c1f1c1c1c1c",
            "https://user:pass@example.com/",
            "https://user@example.com/",
            "https://:pass@example.com/",
            "data:text/html,<p>x</p>",
            "about:blank",
            "about:srcdoc",
            "wss://example.com/",
            "file:///etc/passwd",
            "HTTPS-ish://example.com/",
            "not a url",
            "",
        ] {
            assert!(!script_matches(&any, url), "{url}");
        }
        // An exact list still matches a `blob:` document by its serialized origin, as before.
        assert!(script_matches(
            &exact("https://example.com"),
            "blob:https://example.com/0b6b7d1e"
        ));
    }

    #[test]
    fn messages_round_trip() {
        let message = RendererMessage::Bound {
            nonce: "n".into(),
            document: Some(3),
            url: "https://a.test/".into(),
            origin: "https://a.test".into(),
            injected: vec!["a".into()],
            seal: "s".into(),
            pid: 1,
        };
        let json = serde_json::to_string(&message).expect("encode");
        assert_eq!(
            serde_json::from_str::<RendererMessage>(&json).expect("decode"),
            message
        );
        let failed = RendererMessage::BindFailed {
            url: "https://a.test/".into(),
        };
        let json = serde_json::to_string(&failed).expect("encode");
        assert_eq!(
            serde_json::from_str::<RendererMessage>(&json).expect("decode"),
            failed
        );
    }

    #[test]
    fn origins_serialize_like_the_registry() {
        assert_eq!(origin_of("https://a.test:443/x"), "https://a.test");
        assert_eq!(origin_of("http://127.0.0.1:8080/"), "http://127.0.0.1:8080");
        assert_eq!(origin_of("about:blank"), "null");
        assert_eq!(origin_of("not a url"), "null");
    }

    #[test]
    fn only_the_bundled_frontend_is_a_devtools_frontend() {
        assert!(is_devtools_frontend_url(DEVTOOLS_FRONTEND_URL));
        assert!(is_devtools_frontend_url(
            "devtools://devtools/bundled/devtools_app.html?panel=elements#x"
        ));
        for url in [
            "devtools://devtools/bundled/inspector.html",
            "devtools://evil/bundled/devtools_app.html",
            "devtools://user@devtools/bundled/devtools_app.html",
            "https://devtools/bundled/devtools_app.html",
            "http://127.0.0.1/bundled/devtools_app.html",
            "devtools://devtools/bundled/devtools_app.html/..",
            "about:blank",
            "not a url",
        ] {
            assert!(!is_devtools_frontend_url(url), "{url}");
        }
    }

    #[test]
    fn the_bridge_source_owns_send_message_to_backend() {
        assert!(DEVTOOLS_BRIDGE_SOURCE.starts_with("(function (send)"));
        assert!(DEVTOOLS_BRIDGE_SOURCE.contains("'sendMessageToBackend'"));
        assert!(DEVTOOLS_BRIDGE_SOURCE.contains("configurable: false"));
        assert!(DEVTOOLS_BRIDGE_SOURCE.contains("'InspectorFrontendHost'"));
    }

    #[test]
    fn a_fill_never_shows_its_credential() {
        let message = BrowserMessage::FillCredential {
            ticket: 1,
            nonce: "n".into(),
            origin: "https://a.test".into(),
            field: FillField::Password,
            target: FillTarget::Auto {
                prefer_focused: true,
            },
            value: RendererSecret::new("s3cr\u{e9}t"),
            lock: true,
        };
        let debug = format!("{message:?}");
        assert!(
            !debug.contains("s3cr") && debug.contains("[REDACTED]"),
            "{debug}"
        );
        let json = serde_json::to_string(&message).expect("encode");
        assert_eq!(
            serde_json::from_str::<BrowserMessage>(&json).expect("decode"),
            message
        );
    }

    #[test]
    fn the_fill_source_never_spreads_iterates_or_takes_the_value_as_source() {
        let source = CREDENTIAL_FILL_SOURCE;
        assert!(source.starts_with("(() => {") && source.ends_with("})()"));
        assert!(!source.contains("..."), "no spread or rest");
        assert!(!source.contains(" of "), "no for-of");
        assert!(
            !source.contains(".push("),
            "no page-replaceable Array methods"
        );
        assert!(source.contains("'__t3codeCredentialLocked'"));
        assert!(source.contains("Symbol.for('t3code.credentialFilled')"));
        for code in [
            "filled",
            "origin_mismatch",
            "field_not_found",
            "incompatible_field",
            "insert_failed",
        ] {
            assert!(source.contains(&format!("'{code}'")), "{code}");
            assert_ne!(FillOutcome::from_code(code), FillOutcome::DocumentChanged);
        }
    }

    #[test]
    fn fill_codes_map_and_classify() {
        assert_eq!(FillOutcome::from_code("filled"), FillOutcome::Filled);
        assert_eq!(FillOutcome::from_code("weird"), FillOutcome::InsertFailed);
        assert!(FillOutcome::FieldNotFound.before_exposure());
        assert!(FillOutcome::OriginMismatch.before_exposure());
        assert!(!FillOutcome::InsertFailed.before_exposure());
        assert!(!FillOutcome::Filled.before_exposure());
    }

    #[test]
    fn the_sealed_source_quotes_everything() {
        let wrapped = sealed_isolated_source("s\"eal", "1 + \"x\"");
        assert!(wrapped.contains(r#""s\"eal""#));
        assert!(wrapped.contains(r#""1 + \"x\"""#));
        assert!(wrapped.contains(SEAL_GLOBAL));
    }
}
