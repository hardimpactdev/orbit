//! Chromium request contexts for [`BrowserProfile`]s on macOS.
//!
//! The shared profile is CEF's global context, as it always was. Each panel profile is a context
//! of its own, made once per panel id on the main thread and kept for the process's life. Its
//! folder is a direct child of the profile root: CEF requires a context's folder beneath the root,
//! and Chromium makes a disk profile only one level down (deeper, it logs "Cannot create profile"
//! and keeps the profile in memory). A panel profile that cannot be made is an error: the view is
//! never opened in the shared profile instead.
//!
//! An ephemeral profile is a memory-only context of one page's own (an empty `cache_path`): made
//! on first use, it shares no cookies, storage or cache with any other context, writes nothing
//! to disk, and is dropped by [`close`] once its page closes.
//!
//! A panel page's service and shared workers send their requests with no browser, so the view's
//! own request handler never sees them. Once a view with a [`RequestPolicy`] opens in a panel's
//! or an ephemeral profile, the profile's context handler holds those browser-less requests to
//! the view's worker policy ([`RequestPolicy::worker_policy`]).

use crate::profile::{BrowserProfile, ProfileStatus, panel_profile_dir, prepare_panel_dir};
use crate::{RequestPolicy, WebError};
use cef::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::raw::c_int;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The Chromium profile root (`root_cache_path`) of the running runtime.
static PROFILE_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The policy a panel profile's workers are held to, once a policy view opened in it.
type WorkerPolicySlot = Arc<Mutex<Option<Arc<dyn RequestPolicy>>>>;

/// A panel's request context and whether Chromium finished loading its profile.
struct PanelContext {
    context: RequestContext,
    ready: Arc<AtomicBool>,
    workers: WorkerPolicySlot,
    /// Whether network prediction has been turned off in it yet.
    prediction_off: bool,
}

impl PanelContext {
    /// The context and whether it has loaded, turning network prediction off once it has.
    fn current(&mut self) -> (RequestContext, bool) {
        let ready = self.ready.load(Ordering::Acquire);
        if ready && !self.prediction_off {
            self.prediction_off = true;
            disable_network_prediction(&self.context);
        }
        (self.context.clone(), ready)
    }
}

thread_local! {
    /// Panel id to its request context. Only the main thread (CEF's UI thread) touches it.
    static PANEL_CONTEXTS: RefCell<HashMap<String, PanelContext>> =
        RefCell::new(HashMap::new());
    /// Ephemeral profile id to its memory-only request context. Main thread only.
    static EPHEMERAL_CONTEXTS: RefCell<HashMap<u64, PanelContext>> =
        RefCell::new(HashMap::new());
}

// Refuses a panel worker's request before it leaves when the panel's policy does.
wrap_resource_request_handler! {
    struct WorkerRequestHandler {
        policy: Arc<dyn RequestPolicy>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            match request {
                Some(request) if super::toolbar_hooks::admit(Some(&*self.policy), request) => {
                    ReturnValue::CONTINUE
                }
                _ => ReturnValue::CANCEL,
            }
        }

        fn on_resource_redirect(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _response: Option<&mut Response>,
            new_url: Option<&mut CefString>,
        ) {
            if let Some(request) = request {
                super::toolbar_hooks::hold_redirect(Some(&*self.policy), request, new_url);
            }
        }
    }
}

// Notes when Chromium has loaded a panel's profile from disk, and holds the panel's workers to
// its policy.
wrap_request_context_handler! {
    struct ReadyHandler {
        ready: Arc<AtomicBool>,
        workers: WorkerPolicySlot,
    }

    impl RequestContextHandler {
        fn on_request_context_initialized(&self, _request_context: Option<&mut RequestContext>) {
            self.ready.store(true, Ordering::Release);
        }

        // Chromium asks here only when no browser's handler took the request: a policy view's
        // handler takes every request of its page, so what reaches here is a service or shared
        // worker's (its script fetch included, which may name the registering browser).
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _is_navigation: c_int,
            _is_download: c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut c_int>,
        ) -> Option<ResourceRequestHandler> {
            let policy = self.workers.lock().ok().and_then(|slot| slot.clone())?;
            Some(WorkerRequestHandler::new(policy))
        }
    }
}

/// Chromium's network prediction preference, and its value that turns it off
/// (`NetworkPredictionOptions::kDisabled`).
const NETWORK_PREDICTION: &str = "net.network_prediction_options";
const NETWORK_PREDICTION_DISABLED: c_int = 2;

/// Turns off Chromium's speculative connections in a panel's profile: without it Chromium opens
/// TCP connections to an origin a panel page merely points at (a link it presses, a navigation it
/// starts), which the request hooks never see because no request is made. The shared profile of
/// Browser tabs keeps its prediction. Runs on CEF's UI thread once the profile has loaded (CEF
/// refuses preference changes from `on_request_context_initialized` itself).
fn disable_network_prediction(context: &RequestContext) {
    let name = CefString::from(NETWORK_PREDICTION);
    if context.can_set_preference(Some(&name)) != 1 {
        super::view::trace("panel profile: network prediction cannot be turned off");
        return;
    }
    let Some(mut value) = value_create() else {
        return;
    };
    value.set_int(NETWORK_PREDICTION_DISABLED);
    // CEF refuses the call outright without a string to write an error into, and a default
    // `CefString` has none.
    let mut error = CefString::from(" ");
    if context.set_preference(Some(&name), Some(&mut value), Some(&mut error)) != 1 {
        super::view::trace(&format!(
            "panel profile: network prediction stays on: {error}"
        ));
    }
}

/// Holds the browser-less requests of `profile`'s workers to `policy`. Only a panel's own
/// profile is held; the shared profile's workers belong to Browser tabs and are never held.
pub(crate) fn hold_workers_to(profile: &BrowserProfile, policy: Arc<dyn RequestPolicy>) {
    let hold = |context: Option<&PanelContext>| {
        if let Some(context) = context
            && let Ok(mut slot) = context.workers.lock()
        {
            *slot = Some(policy.clone());
        }
    };
    match profile {
        BrowserProfile::Shared => {}
        BrowserProfile::Panel(id) => PANEL_CONTEXTS.with(|c| hold(c.borrow().get(id))),
        BrowserProfile::Ephemeral(id) => EPHEMERAL_CONTEXTS.with(|c| hold(c.borrow().get(id))),
    }
}

/// Drops an ephemeral profile's context; Chromium frees it with its last view. Other profiles
/// are kept for the process's life.
pub(crate) fn close(profile: &BrowserProfile) {
    if let BrowserProfile::Ephemeral(id) = profile {
        EPHEMERAL_CONTEXTS.with(|contexts| contexts.borrow_mut().remove(id));
    }
}

/// Records the profile root `host::start` gives CEF.
pub(crate) fn set_root(root: PathBuf) {
    if let Ok(mut slot) = PROFILE_ROOT.lock() {
        *slot = Some(root);
    }
}

fn root() -> Option<PathBuf> {
    PROFILE_ROOT.lock().ok().and_then(|slot| slot.clone())
}

/// Drops the cached panel contexts, ahead of CEF shutting down.
pub(crate) fn forget_panel_contexts() {
    PANEL_CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
    EPHEMERAL_CONTEXTS.with(|contexts| contexts.borrow_mut().clear());
}

fn profile_error(why: impl std::fmt::Display) -> WebError {
    WebError::Profile(why.to_string())
}

/// Starts opening `profile` if needed and says whether views can be made in it yet. Chromium
/// loads a disk profile asynchronously; a view asked for before then cannot be made.
pub(crate) fn open(profile: &BrowserProfile) -> Result<ProfileStatus, WebError> {
    match profile {
        BrowserProfile::Shared => Ok(ProfileStatus::Ready),
        BrowserProfile::Panel(id) => Ok(status(panel_context(id)?.1)),
        BrowserProfile::Ephemeral(id) => Ok(status(ephemeral_context(*id)?.1)),
    }
}

fn status(ready: bool) -> ProfileStatus {
    if ready {
        ProfileStatus::Ready
    } else {
        ProfileStatus::Opening
    }
}

/// The request context `profile`'s views use. Call on CEF's UI thread (the main thread).
pub(crate) fn request_context(profile: &BrowserProfile) -> Result<RequestContext, WebError> {
    match profile {
        BrowserProfile::Shared => request_context_get_global_context()
            .ok_or_else(|| WebError::Runtime("CEF has no global request context".into())),
        BrowserProfile::Panel(id) => ready_context(panel_context(id)?),
        BrowserProfile::Ephemeral(id) => ready_context(ephemeral_context(*id)?),
    }
}

fn ready_context((context, ready): (RequestContext, bool)) -> Result<RequestContext, WebError> {
    if ready {
        Ok(context)
    } else {
        Err(profile_error(
            "Chromium is still opening it; wait until WebRuntime::open_profile says Ready",
        ))
    }
}

/// The ephemeral profile's memory-only context, made on first use, and whether it has loaded.
fn ephemeral_context(id: u64) -> Result<(RequestContext, bool), WebError> {
    if currently_on(ThreadId::UI) != 1 {
        return Err(profile_error(
            "ephemeral profiles are made on the main thread only",
        ));
    }
    if let Some(cached) = EPHEMERAL_CONTEXTS.with(|contexts| {
        contexts
            .borrow_mut()
            .get_mut(&id)
            .map(PanelContext::current)
    }) {
        return Ok(cached);
    }
    // No cache path: Chromium keeps the whole profile in memory, apart from every other one.
    let settings = RequestContextSettings {
        persist_session_cookies: 0,
        ..Default::default()
    };
    let ready = Arc::new(AtomicBool::new(false));
    let workers: WorkerPolicySlot = Arc::new(Mutex::new(None));
    let mut handler = ReadyHandler::new(ready.clone(), workers.clone());
    let context = request_context_create_context(Some(&settings), Some(&mut handler))
        .ok_or_else(|| profile_error("Chromium could not create the ephemeral profile"))?;
    let cache_path = CefString::from(&context.cache_path()).to_string();
    if context.is_global() == 1 || !cache_path.is_empty() {
        return Err(profile_error(format!(
            "Chromium would not keep the ephemeral profile in memory (it chose {cache_path:?})"
        )));
    }
    let loaded = ready.load(Ordering::Acquire);
    EPHEMERAL_CONTEXTS.with(|contexts| {
        contexts.borrow_mut().insert(
            id,
            PanelContext {
                context: context.clone(),
                ready,
                workers,
                prediction_off: false,
            },
        );
    });
    Ok((context, loaded))
}

/// The panel's context, made on first use, and whether its profile has loaded.
fn panel_context(panel_id: &str) -> Result<(RequestContext, bool), WebError> {
    if panel_id.is_empty() {
        return Err(profile_error("the panel has no id"));
    }
    if currently_on(ThreadId::UI) != 1 {
        return Err(profile_error(
            "panel profiles are made on the main thread only",
        ));
    }
    if let Some(cached) = PANEL_CONTEXTS.with(|contexts| {
        contexts
            .borrow_mut()
            .get_mut(panel_id)
            .map(PanelContext::current)
    }) {
        return Ok(cached);
    }
    let root = root().ok_or_else(|| profile_error("Chromium has not started"))?;
    let dir = panel_profile_dir(&root, panel_id);
    if dir.parent() != Some(root.as_path()) {
        return Err(profile_error(format!(
            "{} is not directly in the profile root",
            dir.display()
        )));
    }
    prepare_panel_dir(&dir).map_err(profile_error)?;
    let settings = RequestContextSettings {
        cache_path: CefString::from(dir.to_string_lossy().as_ref()),
        persist_session_cookies: 1,
        ..Default::default()
    };
    let ready = Arc::new(AtomicBool::new(false));
    let workers: WorkerPolicySlot = Arc::new(Mutex::new(None));
    let mut handler = ReadyHandler::new(ready.clone(), workers.clone());
    let context = request_context_create_context(Some(&settings), Some(&mut handler))
        .ok_or_else(|| profile_error("Chromium could not create the panel's profile"))?;
    // CEF falls back to a memory-only profile when it rejects the folder; that is a failure here.
    let cache_path = CefString::from(&context.cache_path()).to_string();
    if context.is_global() == 1 || cache_path.is_empty() {
        return Err(profile_error(format!(
            "Chromium would not keep the panel's profile in {}",
            dir.display()
        )));
    }
    let loaded = ready.load(Ordering::Acquire);
    PANEL_CONTEXTS.with(|contexts| {
        contexts.borrow_mut().insert(
            panel_id.to_owned(),
            PanelContext {
                context: context.clone(),
                ready,
                workers,
                prediction_off: false,
            },
        );
    });
    Ok((context, loaded))
}
