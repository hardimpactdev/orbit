//! Chromium request contexts for [`BrowserProfile`]s on macOS.
//!
//! The shared profile is CEF's global context, as it always was. Each panel profile is a context
//! of its own, made once per panel id on the main thread and kept for the process's life. Its
//! folder is a direct child of the profile root: CEF requires a context's folder beneath the root,
//! and Chromium makes a disk profile only one level down (deeper, it logs "Cannot create profile"
//! and keeps the profile in memory). A panel profile that cannot be made is an error: the view is
//! never opened in the shared profile instead.

use crate::WebError;
use crate::profile::{BrowserProfile, ProfileStatus, panel_profile_dir, prepare_panel_dir};
use cef::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The Chromium profile root (`root_cache_path`) of the running runtime.
static PROFILE_ROOT: Mutex<Option<PathBuf>> = Mutex::new(None);

/// A panel's request context and whether Chromium finished loading its profile.
struct PanelContext {
    context: RequestContext,
    ready: Arc<AtomicBool>,
}

thread_local! {
    /// Panel id to its request context. Only the main thread (CEF's UI thread) touches it.
    static PANEL_CONTEXTS: RefCell<HashMap<String, PanelContext>> =
        RefCell::new(HashMap::new());
}

// Notes when Chromium has loaded a panel's profile from disk.
wrap_request_context_handler! {
    struct ReadyHandler {
        ready: Arc<AtomicBool>,
    }

    impl RequestContextHandler {
        fn on_request_context_initialized(&self, _request_context: Option<&mut RequestContext>) {
            self.ready.store(true, Ordering::Release);
        }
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
}

fn profile_error(why: impl std::fmt::Display) -> WebError {
    WebError::Profile(why.to_string())
}

/// Starts opening `profile` if needed and says whether views can be made in it yet. Chromium
/// loads a disk profile asynchronously; a view asked for before then cannot be made.
pub(crate) fn open(profile: &BrowserProfile) -> Result<ProfileStatus, WebError> {
    match profile {
        BrowserProfile::Shared => Ok(ProfileStatus::Ready),
        BrowserProfile::Panel(id) => {
            let ready = panel_context(id)?.1;
            Ok(if ready {
                ProfileStatus::Ready
            } else {
                ProfileStatus::Opening
            })
        }
    }
}

/// The request context `profile`'s views use. Call on CEF's UI thread (the main thread).
pub(crate) fn request_context(profile: &BrowserProfile) -> Result<RequestContext, WebError> {
    match profile {
        BrowserProfile::Shared => request_context_get_global_context()
            .ok_or_else(|| WebError::Runtime("CEF has no global request context".into())),
        BrowserProfile::Panel(id) => match panel_context(id)? {
            (context, true) => Ok(context),
            (_, false) => Err(profile_error(
                "Chromium is still opening it; wait until WebRuntime::open_profile says Ready",
            )),
        },
    }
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
    let cached = PANEL_CONTEXTS.with(|contexts| {
        contexts
            .borrow()
            .get(panel_id)
            .map(|panel| (panel.context.clone(), panel.ready.load(Ordering::Acquire)))
    });
    if let Some(cached) = cached {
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
    let mut handler = ReadyHandler::new(ready.clone());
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
            },
        );
    });
    Ok((context, loaded))
}
