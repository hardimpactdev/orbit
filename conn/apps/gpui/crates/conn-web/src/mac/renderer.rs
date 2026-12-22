//! The renderer side of host pages (`crate::host_page`): document-start injection, context
//! binding, atomic `ExecuteJs` and atomic `FillCredential`.
//!
//! **Credential fill.** When a host document's main-world context is created, before any page or
//! document-start script, the renderer compiles [`CREDENTIAL_FILL_SOURCE`] there: it captures the
//! native DOM accessors (the `window.origin` getter among them) and yields the fill function,
//! kept beside the binding and never reachable from the page. A `FillCredential` runs in one
//! renderer task: it checks the nonce, that the bound context is still the frame's live main
//! world, the URL's origin, and then (inside the function) the native security origin, so a
//! sandboxed (`null`) or replaced document refuses it. The credential reaches V8 only as a string
//! argument, never as source, and is never retried in another context.
//!
//! [`RendererApp`] is the `App` every CEF helper process runs (`helper.rs`). Its render process
//! handler does nothing for a browser unless that browser was created with the host's
//! `extra_info` ([`EXTRA_ARM_PATH`]); Commander's in-process views carry none and are untouched.
//!
//! It also serves DevTools companions (`crate::host_page::EXTRA_DEVTOOLS_FRONTEND`): in such a
//! browser's main frame, and only while that frame is the bundled frontend, it installs the
//! DevTools bridge before the frontend's first script, and hands the frontend what the browser
//! process sends it (`DevToolsAPI.dispatchMessage`).
//!
//! Every callback here runs on the renderer main thread, so the per-browser state lives in a
//! thread-local.

use crate::host_page::{
    self, BrowserMessage, CREDENTIAL_FILL_SOURCE, DEVTOOLS_BRIDGE_SOURCE, DEVTOOLS_MESSAGE_NAME,
    DOCUMENT_START_URL, EXECUTE_URL, EXTRA_ARM_PATH, EXTRA_DEVTOOLS_FRONTEND, EXTRA_INERT_CSP,
    FillField, FillOutcome, FillTarget, MESSAGE_NAME, RendererMessage, RendererOutcome,
    RendererSecret, SEAL_FENCE_ACK_NAME, SEAL_FENCE_NAME, SEAL_GLOBAL,
};
use cef::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::raw::c_int;
use std::path::PathBuf;

/// The deepest a completion value is serialized.
const MAX_DEPTH: usize = 16;
/// The most values a completion value serializes to, in all; the rest become `null`.
const MAX_VALUES: usize = 100_000;

/// The live main-world context of a host document.
struct BoundContext {
    nonce: String,
    context: V8Context,
    origin: String,
    seal: String,
    /// The document's credential fill function, compiled before any page script.
    fill: Option<V8Value>,
}

struct HostBrowser {
    arm: PathBuf,
    /// A policy page's document policy when its browser was made; the arm's sidecar wins.
    inert_csp: Option<String>,
    current: Option<BoundContext>,
    /// Live browser objects with this id in this process. Navigating can create the next one
    /// before the previous one is destroyed, so the entry goes only with the last.
    objects: usize,
}

/// A DevTools companion browser in this process.
struct FrontendBrowser {
    /// The frontend document's main-world context the bridge was installed in.
    context: Option<V8Context>,
    /// Live browser objects with this id in this process.
    objects: usize,
}

thread_local! {
    static BROWSERS: RefCell<HashMap<c_int, HostBrowser>> = RefCell::new(HashMap::new());
    static FRONTENDS: RefCell<HashMap<c_int, FrontendBrowser>> = RefCell::new(HashMap::new());
}

/// Whether `frame` is a companion's main frame on the bundled frontend.
fn is_frontend_frame(browser_id: c_int, frame: &Frame) -> bool {
    frame.is_main() == 1
        && host_page::is_devtools_frontend_url(&frame_url(frame))
        && FRONTENDS.with(|f| f.borrow().contains_key(&browser_id))
}

// The bridge's native `send`: one frontend message to the browser process.
wrap_v8_handler! {
    struct FrontendSend;

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _retval: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> c_int {
            let Some(text) = arguments
                .and_then(|args| args.first())
                .and_then(Option::as_ref)
                .filter(|value| value.is_string() == 1)
                .map(|value| CefString::from(&value.string_value()).to_string())
            else {
                return 1;
            };
            let Some(context) = v8_context_get_current_context() else {
                return 1;
            };
            let (Some(browser), Some(frame)) = (context.browser(), context.frame()) else {
                return 1;
            };
            if !is_frontend_frame(browser.identifier(), &frame) {
                return 1;
            }
            let Some(mut message) =
                process_message_create(Some(&CefString::from(DEVTOOLS_MESSAGE_NAME)))
            else {
                return 1;
            };
            if let Some(args) = message.argument_list() {
                args.set_string(0, Some(&CefString::from(text.as_str())));
            }
            frame.send_process_message(ProcessId::BROWSER, Some(&mut message));
            1
        }
    }
}

/// Installs the DevTools bridge in a companion's frontend document, before its first script.
fn install_frontend_bridge(browser_id: c_int, context: &V8Context) {
    if context.enter() != 1 {
        return;
    }
    let installed = eval(context, DEVTOOLS_BRIDGE_SOURCE, DOCUMENT_START_URL)
        .ok()
        .flatten()
        .filter(|install| install.is_function() == 1)
        .and_then(|install| {
            let mut handler = FrontendSend::new();
            let send =
                v8_value_create_function(Some(&CefString::from("send")), Some(&mut handler))?;
            install.execute_function(None, Some(&[Some(send)]))
        })
        .is_some_and(|result| result.is_bool() == 1 && result.bool_value() == 1);
    context.exit();
    if installed {
        FRONTENDS.with(|f| {
            if let Some(frontend) = f.borrow_mut().get_mut(&browser_id) {
                frontend.context = Some(context.clone());
            }
        });
    }
}

/// Hands a companion's frontend one CDP envelope from the browser process, only in the document
/// the bridge was installed in.
fn dispatch_to_frontend(browser: &Browser, text: &str) {
    let Some(frame) = browser.main_frame() else {
        return;
    };
    let id = browser.identifier();
    if !is_frontend_frame(id, &frame) {
        return;
    }
    let live = frame.v8_context();
    let context = FRONTENDS.with(|f| f.borrow().get(&id).and_then(|b| b.context.clone()));
    let Some(context) = context.filter(|c| {
        c.is_valid() == 1
            && live
                .clone()
                .is_some_and(|mut live| c.is_same(Some(&mut live)) == 1)
    }) else {
        return;
    };
    if context.enter() != 1 {
        return;
    }
    if let Some(global) = context.global() {
        // The embedder's queueing `DevToolsAPI`, or the frontend's own API when it has none.
        let target = ["DevToolsAPI", "InspectorFrontendAPI"]
            .into_iter()
            .find_map(|name| {
                let mut api = global
                    .value_bykey(Some(&CefString::from(name)))
                    .filter(|api| api.is_object() == 1)?;
                let dispatch = api
                    .value_bykey(Some(&CefString::from("dispatchMessage")))
                    .filter(|f| f.is_function() == 1)?;
                let argument = v8_value_create_string(Some(&CefString::from(text)));
                dispatch.execute_function(Some(&mut api), Some(&[argument]))
            });
        let _ = target;
    }
    context.exit();
}

fn send(frame: &Frame, message: &RendererMessage) {
    let Ok(json) = serde_json::to_string(message) else {
        return;
    };
    let Some(mut process_message) = process_message_create(Some(&CefString::from(MESSAGE_NAME)))
    else {
        return;
    };
    let Some(args) = process_message.argument_list() else {
        return;
    };
    if args.set_string(0, Some(&CefString::from(json.as_str()))) != 1 {
        return;
    }
    frame.send_process_message(ProcessId::BROWSER, Some(&mut process_message));
}

fn frame_url(frame: &Frame) -> String {
    CefString::from(&frame.url()).to_string()
}

/// Whether `context` is `frame`'s main world (rather than an isolated world).
fn is_main_world(frame: &Frame, context: &V8Context) -> bool {
    frame
        .v8_context()
        .is_some_and(|mut main| context.is_same(Some(&mut main)) == 1)
}

/// Read-only, non-enumerable and non-configurable.
fn sealed_attribute() -> V8Propertyattribute {
    V8Propertyattribute::from(
        sys::cef_v8_propertyattribute_t::V8_PROPERTY_ATTRIBUTE_DONTENUM
            | sys::cef_v8_propertyattribute_t::V8_PROPERTY_ATTRIBUTE_READONLY
            | sys::cef_v8_propertyattribute_t::V8_PROPERTY_ATTRIBUTE_DONTDELETE,
    )
}

/// Runs `code` in the entered `context`; `Err` carries the exception message.
fn eval(context: &V8Context, code: &str, url: &str) -> Result<Option<V8Value>, String> {
    let mut retval = None;
    let mut exception = None;
    let ok = context.eval(
        Some(&CefString::from(code)),
        Some(&CefString::from(url)),
        1,
        Some(&mut retval),
        Some(&mut exception),
    );
    if ok == 1 {
        Ok(retval)
    } else {
        Err(exception.map_or_else(
            || "script failed".to_owned(),
            |e| CefString::from(&e.message()).to_string(),
        ))
    }
}

/// Serializes a completion value without calling any page-replaceable function such as
/// `JSON.stringify` (getters still run, as they would for any read).
fn to_json(value: Option<&V8Value>, depth: usize, budget: &mut usize) -> serde_json::Value {
    use serde_json::Value;
    let Some(value) = value else {
        return Value::Null;
    };
    if *budget == 0 {
        return Value::Null;
    }
    *budget -= 1;
    if value.is_valid() != 1 || value.is_undefined() == 1 || value.is_null() == 1 {
        return Value::Null;
    }
    if value.is_bool() == 1 {
        return Value::Bool(value.bool_value() == 1);
    }
    if value.is_int() == 1 {
        return Value::from(value.int_value());
    }
    if value.is_uint() == 1 {
        return Value::from(value.uint_value());
    }
    if value.is_double() == 1 {
        return serde_json::Number::from_f64(value.double_value())
            .map_or(Value::Null, Value::Number);
    }
    if value.is_string() == 1 {
        return Value::String(CefString::from(&value.string_value()).to_string());
    }
    if depth >= MAX_DEPTH || value.is_function() == 1 || value.is_promise() == 1 {
        return Value::Null;
    }
    if value.is_array() == 1 {
        let len = usize::try_from(value.array_length())
            .unwrap_or(0)
            .min(*budget);
        return Value::Array(
            (0..len)
                .map(|i| {
                    let item = c_int::try_from(i).ok().and_then(|i| value.value_byindex(i));
                    to_json(item.as_ref(), depth + 1, budget)
                })
                .collect(),
        );
    }
    if value.is_object() == 1 {
        let mut keys = CefStringList::new();
        if value.keys(Some(&mut keys)) != 1 {
            return Value::Object(serde_json::Map::new());
        }
        let mut map = serde_json::Map::new();
        for key in keys {
            if *budget == 0 {
                break;
            }
            let item = value.value_bykey(Some(&CefString::from(key.as_str())));
            let item = to_json(item.as_ref(), depth + 1, budget);
            map.insert(key, item);
        }
        return Value::Object(map);
    }
    Value::Null
}

/// Binds a new main-frame document: claims its arm, runs its document-start scripts before any
/// page script, and reports the binding.
fn bind_main_world(browser_id: c_int, frame: &Frame, context: &V8Context) {
    let Some((arm, inert_csp)) = BROWSERS.with(|b| {
        b.borrow()
            .get(&browser_id)
            .map(|h| (h.arm.clone(), h.inert_csp.clone()))
    }) else {
        return;
    };
    let url = frame_url(frame);
    let (Some(nonce), Some(seal)) = (host_page::random_hex(), host_page::random_hex()) else {
        // Without randomness nothing is bound; ExecuteJs then always reports DocumentChanged.
        send(frame, &RendererMessage::BindFailed { url });
        return;
    };
    let origin = host_page::origin_of(&url);
    let armed = host_page::claim_arm(&arm, &nonce);
    let mut injected = Vec::new();
    let mut fill = None;
    // A policy page's document without a response carries no policy of its own: add it before
    // anything else runs (the request hooks never see a WebSocket).
    let inert_csp = inert_csp
        .filter(|_| host_page::is_inert_document_url(&url))
        .map(|initial| host_page::read_inert_csp(&arm).unwrap_or(initial));
    if context.enter() == 1 {
        if let Some(csp) = inert_csp.as_deref() {
            let placed = eval(
                context,
                &host_page::inert_csp_source(csp),
                DOCUMENT_START_URL,
            )
            .ok()
            .flatten()
            .is_some_and(|value| value.is_bool() == 1 && value.bool_value() == 1);
            if !placed {
                // Without its policy the document runs nothing of the controller's.
                context.exit();
                send(frame, &RendererMessage::BindFailed { url });
                return;
            }
        }
        // First, before the controller's document-start scripts and the page's own.
        fill = eval(context, CREDENTIAL_FILL_SOURCE, DOCUMENT_START_URL)
            .ok()
            .flatten()
            .filter(|fill| fill.is_function() == 1);
        if let Some(armed) = armed.as_ref() {
            for script in host_page::scripts_for(armed, &url) {
                if eval(context, &script.source, DOCUMENT_START_URL).is_ok() {
                    injected.push(script.id.clone());
                }
            }
        }
        context.exit();
    }
    BROWSERS.with(|b| {
        if let Some(host) = b.borrow_mut().get_mut(&browser_id) {
            host.current = Some(BoundContext {
                nonce: nonce.clone(),
                context: context.clone(),
                origin: origin.clone(),
                seal: seal.clone(),
                fill,
            });
        }
    });
    send(
        frame,
        &RendererMessage::Bound {
            nonce,
            document: armed.map(|a| a.document),
            url,
            origin,
            injected,
            seal,
            pid: std::process::id(),
        },
    );
}

/// Seals a non-main world of the bound document: only there is [`SEAL_GLOBAL`] the document's
/// seal, read-only and non-configurable, before any script of that world runs.
fn seal_isolated_world(browser_id: c_int, context: &V8Context) {
    let seal = BROWSERS.with(|b| {
        b.borrow()
            .get(&browser_id)
            .and_then(|h| h.current.as_ref())
            .filter(|bound| bound.context.is_valid() == 1)
            .map(|bound| bound.seal.clone())
    });
    let Some(seal) = seal else {
        return;
    };
    if context.enter() != 1 {
        return;
    }
    if let (Some(global), Some(mut value)) = (
        context.global(),
        v8_value_create_string(Some(&CefString::from(seal.as_str()))),
    ) {
        global.set_value_bykey(
            Some(&CefString::from(SEAL_GLOBAL)),
            Some(&mut value),
            sealed_attribute(),
        );
    }
    context.exit();
}

/// Runs an accepted `ExecuteJs` only in the context and origin it was accepted for.
fn execute(browser: &Browser, ticket: u64, nonce: &str, origin: &str, source: &str) {
    let Some(frame) = browser.main_frame() else {
        return;
    };
    // Reading the frame's main-world context first creates it for a document that has none yet,
    // which binds that document (and so changes the current nonce) before the check below.
    let live = frame.v8_context();
    let browser_id = browser.identifier();
    let bound = BROWSERS.with(|b| {
        b.borrow().get(&browser_id).and_then(|h| {
            h.current
                .as_ref()
                .map(|c| (c.nonce.clone(), c.context.clone(), c.origin.clone()))
        })
    });
    let current = bound.filter(|(bound_nonce, context, _)| {
        bound_nonce == nonce
            && context.is_valid() == 1
            && live
                .clone()
                .is_some_and(|mut live| context.is_same(Some(&mut live)) == 1)
    });
    let outcome = match current {
        Some((_, context, bound_origin)) => {
            let actual = host_page::origin_of(&frame_url(&frame));
            if actual != origin || bound_origin != origin {
                RendererOutcome::OriginMismatch { actual }
            } else if context.enter() != 1 {
                RendererOutcome::DocumentChanged
            } else {
                let result = eval(&context, source, EXECUTE_URL);
                let outcome = match result {
                    Ok(value) => RendererOutcome::Value {
                        json: to_json(value.as_ref(), 0, &mut { MAX_VALUES }).to_string(),
                    },
                    Err(message) => RendererOutcome::Exception { message },
                };
                context.exit();
                outcome
            }
        }
        _ => RendererOutcome::DocumentChanged,
    };
    send(&frame, &RendererMessage::Result { ticket, outcome });
}

/// One accepted credential fill.
struct FillRequest {
    ticket: u64,
    nonce: String,
    origin: String,
    field: FillField,
    target: FillTarget,
    value: RendererSecret,
    lock: bool,
}

/// Whether `origin` is a serialized `http` or `https` tuple origin.
fn is_web_origin(origin: &str) -> bool {
    url::Url::parse(origin).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.origin().is_tuple()
            && url.origin().ascii_serialization() == origin
    })
}

/// Runs an accepted `FillCredential` in one task, only in the context and origin it was accepted
/// for, and answers it.
fn fill_credential(browser: &Browser, request: FillRequest) {
    let Some(frame) = browser.main_frame() else {
        return;
    };
    let live = frame.v8_context();
    let browser_id = browser.identifier();
    let bound = BROWSERS.with(|b| {
        b.borrow().get(&browser_id).and_then(|h| {
            h.current.as_ref().map(|c| {
                (
                    c.nonce.clone(),
                    c.context.clone(),
                    c.origin.clone(),
                    c.fill.clone(),
                )
            })
        })
    });
    let current = bound.filter(|(bound_nonce, context, _, _)| {
        *bound_nonce == request.nonce
            && context.is_valid() == 1
            && live
                .clone()
                .is_some_and(|mut live| context.is_same(Some(&mut live)) == 1)
    });
    let outcome = match current {
        None => FillOutcome::DocumentChanged,
        Some((_, mut context, bound_origin, fill)) => {
            let actual = host_page::origin_of(&frame_url(&frame));
            if !is_web_origin(&request.origin)
                || actual != request.origin
                || bound_origin != request.origin
            {
                FillOutcome::OriginMismatch
            } else {
                match fill {
                    // Without the function compiled before the page's scripts, nothing runs.
                    None => FillOutcome::InsertFailed,
                    Some(fill) => run_fill(&fill, &mut context, &request),
                }
            }
        }
    };
    send(
        &frame,
        &RendererMessage::FillResult {
            ticket: request.ticket,
            nonce: request.nonce,
            outcome,
        },
    );
}

/// Calls the document's fill function; the credential is a V8 string argument only.
fn run_fill(fill: &V8Value, context: &mut V8Context, request: &FillRequest) -> FillOutcome {
    let string = |text: &str| v8_value_create_string(Some(&CefString::from(text)));
    let (selector, prefer_focused) = match &request.target {
        FillTarget::Selector { css } => (string(css), false),
        FillTarget::Auto { prefer_focused } => (v8_value_create_null(), *prefer_focused),
    };
    let arguments = [
        v8_value_create_string(Some(&CefString::from(request.value.expose()))),
        string(request.field.as_str()),
        selector,
        v8_value_create_bool(c_int::from(prefer_focused)),
        v8_value_create_bool(c_int::from(request.lock)),
        string(&request.origin),
    ];
    if arguments.iter().any(Option::is_none) {
        return FillOutcome::InsertFailed;
    }
    let result = fill.execute_function_with_context(Some(context), None, Some(&arguments));
    match result.filter(|value| value.is_string() == 1) {
        Some(code) => FillOutcome::from_code(&CefString::from(&code.string_value()).to_string()),
        None => FillOutcome::InsertFailed,
    }
}

wrap_render_process_handler! {
    pub(crate) struct HostRenderProcessHandler {
        loads: LoadHandler,
    }

    impl RenderProcessHandler {
        fn on_browser_created(
            &self,
            browser: Option<&mut Browser>,
            extra_info: Option<&mut DictionaryValue>,
        ) {
            let (Some(browser), Some(extra)) = (browser, extra_info) else {
                return;
            };
            if extra.has_key(Some(&CefString::from(EXTRA_DEVTOOLS_FRONTEND))) == 1 {
                FRONTENDS.with(|f| {
                    f.borrow_mut()
                        .entry(browser.identifier())
                        .or_insert(FrontendBrowser {
                            context: None,
                            objects: 0,
                        })
                        .objects += 1;
                });
                return;
            }
            let key = CefString::from(EXTRA_ARM_PATH);
            if extra.has_key(Some(&key)) != 1 {
                return;
            }
            let arm = PathBuf::from(CefString::from(&extra.string(Some(&key))).to_string());
            if !arm.is_absolute() {
                return;
            }
            let csp_key = CefString::from(EXTRA_INERT_CSP);
            let inert_csp = (extra.has_key(Some(&csp_key)) == 1)
                .then(|| CefString::from(&extra.string(Some(&csp_key))).to_string());
            let id = browser.identifier();
            BROWSERS.with(|b| {
                b.borrow_mut()
                    .entry(id)
                    .or_insert(HostBrowser {
                        arm,
                        inert_csp,
                        current: None,
                        objects: 0,
                    })
                    .objects += 1;
            });
        }

        fn on_browser_destroyed(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                let id = browser.identifier();
                FRONTENDS.with(|f| {
                    let mut frontends = f.borrow_mut();
                    if let Some(frontend) = frontends.get_mut(&id) {
                        frontend.objects = frontend.objects.saturating_sub(1);
                        if frontend.objects == 0 {
                            frontends.remove(&id);
                        }
                    }
                });
                BROWSERS.with(|b| {
                    let mut browsers = b.borrow_mut();
                    if let Some(host) = browsers.get_mut(&id) {
                        host.objects = host.objects.saturating_sub(1);
                        if host.objects == 0 {
                            browsers.remove(&id);
                        }
                    }
                });
            }
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.loads.clone())
        }

        fn on_context_created(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(browser), Some(frame), Some(context)) = (browser, frame, context) else {
                return;
            };
            let id = browser.identifier();
            if is_frontend_frame(id, frame) {
                if is_main_world(frame, context) {
                    install_frontend_bridge(id, context);
                }
                return;
            }
            if frame.is_main() != 1 || !BROWSERS.with(|b| b.borrow().contains_key(&id)) {
                return;
            }
            if is_main_world(frame, context) {
                bind_main_world(id, frame, context);
            } else {
                seal_isolated_world(id, context);
            }
        }

        fn on_context_released(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(browser), Some(frame), Some(context)) = (browser, frame, context) else {
                return;
            };
            if frame.is_main() != 1 {
                return;
            }
            let id = browser.identifier();
            let released = BROWSERS.with(|b| {
                let mut browsers = b.borrow_mut();
                let host = browsers.get_mut(&id)?;
                let is_current = host
                    .current
                    .as_ref()
                    .is_some_and(|c| c.context.is_same(Some(context)) == 1);
                if is_current {
                    host.current.take().map(|c| c.nonce)
                } else {
                    None
                }
            });
            if let Some(nonce) = released {
                send(frame, &RendererMessage::Released { nonce });
            }
        }

        fn on_process_message_received(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> c_int {
            let (Some(browser), Some(message)) = (browser, message) else {
                return 0;
            };
            if source_process != ProcessId::BROWSER {
                return 0;
            }
            let name = CefString::from(&message.name()).to_string();
            if name == SEAL_FENCE_NAME {
                // An input fence: this renderer handles its messages in order, so answering now
                // tells the browser everything sent to this frame before it was handled. Any
                // frame's renderer answers, a cross-process iframe's included.
                let Some(frame) = frame else {
                    return 0;
                };
                let fence = message
                    .argument_list()
                    .map(|args| CefString::from(&args.string(0)).to_string())
                    .unwrap_or_default();
                let Some(mut ack) =
                    process_message_create(Some(&CefString::from(SEAL_FENCE_ACK_NAME)))
                else {
                    return 1;
                };
                if let Some(args) = ack.argument_list() {
                    args.set_string(0, Some(&CefString::from(fence.as_str())));
                }
                frame.send_process_message(ProcessId::BROWSER, Some(&mut ack));
                return 1;
            }
            if name == DEVTOOLS_MESSAGE_NAME {
                if !FRONTENDS.with(|f| f.borrow().contains_key(&browser.identifier())) {
                    return 0;
                }
                let text = message
                    .argument_list()
                    .map(|args| CefString::from(&args.string(0)).to_string())
                    .unwrap_or_default();
                dispatch_to_frontend(browser, &text);
                return 1;
            }
            if name != MESSAGE_NAME {
                return 0;
            }
            let id = browser.identifier();
            if !BROWSERS.with(|b| b.borrow().contains_key(&id)) {
                return 0;
            }
            let json = message
                .argument_list()
                .map(|args| CefString::from(&args.string(0)).to_string())
                .unwrap_or_default();
            match serde_json::from_str::<BrowserMessage>(&json) {
                Ok(BrowserMessage::Execute {
                    ticket,
                    nonce,
                    origin,
                    source,
                }) => execute(browser, ticket, &nonce, &origin, &source),
                Ok(BrowserMessage::FillCredential {
                    ticket,
                    nonce,
                    origin,
                    field,
                    target,
                    value,
                    lock,
                }) => fill_credential(
                    browser,
                    FillRequest {
                        ticket,
                        nonce,
                        origin,
                        field,
                        target,
                        value,
                        lock,
                    },
                ),
                Err(_) => {}
            }
            1
        }
    }
}

wrap_load_handler! {
    pub(crate) struct HostRendererLoads;

    impl LoadHandler {
        // A main-frame document committed: create its main-world context now, so it is bound
        // (and its document-start scripts run) even if the page itself never runs a script, and
        // always before the parser reaches the first one.
        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            let (Some(browser), Some(frame)) = (browser, frame) else {
                return;
            };
            let id = browser.identifier();
            if frame.is_main() == 1 && BROWSERS.with(|b| b.borrow().contains_key(&id)) {
                let _ = frame.v8_context();
            }
        }
    }
}

wrap_app! {
    pub(crate) struct RendererApp;

    impl App {
        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(HostRenderProcessHandler::new(HostRendererLoads::new()))
        }
    }
}
