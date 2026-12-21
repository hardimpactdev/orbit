//! The renderer side of host pages (`crate::host_page`): document-start injection, context
//! binding and atomic `ExecuteJs`.
//!
//! [`RendererApp`] is the `App` every CEF helper process runs (`helper.rs`). Its render process
//! handler does nothing for a browser unless that browser was created with the host's
//! `extra_info` ([`EXTRA_ARM_PATH`]); Commander's in-process views carry none and are untouched.
//!
//! Every callback here runs on the renderer main thread, so the per-browser state lives in a
//! thread-local.

use crate::host_page::{
    self, BrowserMessage, DOCUMENT_START_URL, EXECUTE_URL, EXTRA_ARM_PATH, MESSAGE_NAME,
    RendererMessage, RendererOutcome, SEAL_GLOBAL,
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
}

struct HostBrowser {
    arm: PathBuf,
    current: Option<BoundContext>,
    /// Live browser objects with this id in this process. Navigating can create the next one
    /// before the previous one is destroyed, so the entry goes only with the last.
    objects: usize,
}

thread_local! {
    static BROWSERS: RefCell<HashMap<c_int, HostBrowser>> = RefCell::new(HashMap::new());
}

fn send(frame: &Frame, message: &RendererMessage) {
    let Ok(json) = serde_json::to_string(message) else {
        return;
    };
    let Some(mut process_message) = process_message_create(Some(&CefString::from(MESSAGE_NAME)))
    else {
        return;
    };
    if let Some(args) = process_message.argument_list() {
        args.set_string(0, Some(&CefString::from(json.as_str())));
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
    let Some(arm) = BROWSERS.with(|b| b.borrow().get(&browser_id).map(|h| h.arm.clone())) else {
        return;
    };
    let (Some(nonce), Some(seal)) = (host_page::random_hex(), host_page::random_hex()) else {
        // Without randomness nothing is bound; ExecuteJs then always reports DocumentChanged.
        return;
    };
    let url = frame_url(frame);
    let origin = host_page::origin_of(&url);
    let armed = host_page::claim_arm(&arm, &nonce);
    let mut injected = Vec::new();
    if let Some(armed) = armed.as_ref()
        && context.enter() == 1
    {
        for script in host_page::scripts_for(armed, &origin) {
            if eval(context, &script.source, DOCUMENT_START_URL).is_ok() {
                injected.push(script.id.clone());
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
            let key = CefString::from(EXTRA_ARM_PATH);
            if extra.has_key(Some(&key)) != 1 {
                return;
            }
            let arm = PathBuf::from(CefString::from(&extra.string(Some(&key))).to_string());
            if !arm.is_absolute() {
                return;
            }
            let id = browser.identifier();
            BROWSERS.with(|b| {
                b.borrow_mut()
                    .entry(id)
                    .or_insert(HostBrowser {
                        arm,
                        current: None,
                        objects: 0,
                    })
                    .objects += 1;
            });
        }

        fn on_browser_destroyed(&self, browser: Option<&mut Browser>) {
            if let Some(browser) = browser {
                let id = browser.identifier();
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
            _frame: Option<&mut Frame>,
            source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> c_int {
            let (Some(browser), Some(message)) = (browser, message) else {
                return 0;
            };
            if source_process != ProcessId::BROWSER {
                return 0;
            }
            if CefString::from(&message.name()).to_string() != MESSAGE_NAME {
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
