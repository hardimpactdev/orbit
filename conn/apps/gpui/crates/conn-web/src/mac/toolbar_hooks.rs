//! Reads the Laravel Toolbar's response headers natively, as Conn's main process does
//! (`apps/desktop/src/preview/ResponseHeaderRelay.ts`).
//!
//! A page with a Content-Security-Policy gets no inline toolbar data, but every response of a
//! Laravel app carries it in `x-toolbar` / `x-toolbar-summary` headers. CEF hands the browser
//! process each document and fetch/XHR response (`on_resource_response`), headers included, so
//! the host sees them without running any script in the page.

use std::collections::VecDeque;
use std::os::raw::c_int;
use std::sync::{Arc, Mutex};

use cef::*;

use crate::ToolbarResponse;
use crate::request_policy::{RequestKind, ResourceClass, classify};

pub(crate) type ToolbarResponseCallback = Arc<dyn Fn(ToolbarResponse) + Send + Sync>;
pub(crate) type ToolbarResponseSlot = Arc<Mutex<Option<ToolbarResponseCallback>>>;

fn header(response: &mut Response, name: &str) -> Option<String> {
    let value = CefString::from(&response.header_by_name(Some(&CefString::from(name)))).to_string();
    (!value.trim().is_empty()).then_some(value)
}

/// The policy's view of Chromium's resource type.
pub(crate) fn resource_class(kind: ResourceType) -> ResourceClass {
    if kind == ResourceType::MAIN_FRAME || kind == ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME {
        ResourceClass::MainFrame
    } else if kind == ResourceType::SUB_FRAME || kind == ResourceType::NAVIGATION_PRELOAD_SUB_FRAME
    {
        ResourceClass::SubFrame
    } else if kind == ResourceType::XHR
        || kind == ResourceType::PING
        || kind == ResourceType::CSP_REPORT
    {
        ResourceClass::Fetch
    } else if kind == ResourceType::WORKER
        || kind == ResourceType::SHARED_WORKER
        || kind == ResourceType::SERVICE_WORKER
    {
        ResourceClass::Worker
    } else {
        ResourceClass::Other
    }
}

/// What `request` is about to load, for a policy.
fn request_kind(request: &Request) -> (RequestKind, String) {
    let url = CefString::from(&request.url()).to_string();
    let kind = classify(&url, resource_class(request.resource_type()));
    (kind, url)
}

/// Asks `policy` whether `request` may leave; logs a refusal to the trace.
pub(crate) fn admit(policy: Option<&dyn crate::RequestPolicy>, request: &Request) -> bool {
    let (kind, url) = request_kind(request);
    if resource_class(request.resource_type()) == ResourceClass::Worker
        && !crate::popup::admits_worker_script(policy)
    {
        super::view::trace(&crate::load_trace::refused("worker script", "", &url));
        return false;
    }
    let admitted = crate::popup::admits_request(policy, kind, &url);
    if !admitted {
        super::view::trace(&crate::load_trace::refused(
            "request",
            &format!("{kind:?}"),
            &url,
        ));
    }
    admitted
}

/// Asks `policy` whether `request` may follow its redirect to `new_url`; a refused redirect is
/// sent where no request can leave, and the view's hooks refuse it again there.
pub(crate) fn hold_redirect(
    policy: Option<&dyn crate::RequestPolicy>,
    request: &Request,
    new_url: Option<&mut CefString>,
) {
    let Some(new_url) = new_url else {
        return;
    };
    // The request keeps its kind across the redirect: a fetch stays a fetch wherever it lands.
    let (kind, _) = request_kind(request);
    let to = new_url.to_string();
    if !crate::popup::admits_redirect(policy, kind, &to) {
        super::view::trace(&crate::load_trace::refused(
            "redirect",
            &format!("{kind:?}"),
            &to,
        ));
        *new_url = CefString::from(crate::popup::REFUSED_REDIRECT_URL);
    }
}

/// What a [`CspFilter`] holds between calls.
#[derive(Default)]
struct CspFilterState {
    /// Whether the meta has gone into the document (it goes into the first bytes).
    inserted: bool,
    /// Bytes waiting for room in Chromium's output buffer.
    pending: VecDeque<u8>,
}

// Adds a policy view's Content-Security-Policy to an HTML document as it streams in.
wrap_response_filter! {
    pub(crate) struct CspFilter {
        meta: String,
        state: Arc<Mutex<CspFilterState>>,
    }

    impl ResponseFilter {
        fn init_filter(&self) -> c_int {
            1
        }

        fn filter(
            &self,
            data_in: Option<&mut Vec<u8>>,
            data_in_read: Option<&mut usize>,
            data_out: Option<&mut Vec<u8>>,
            data_out_written: Option<&mut usize>,
        ) -> ResponseFilterStatus {
            let Ok(mut state) = self.state.lock() else {
                return ResponseFilterStatus::ERROR;
            };
            let input = data_in.map(|data| data.as_slice()).unwrap_or_default();
            if state.inserted {
                state.pending.extend(input);
            } else if !input.is_empty() {
                let head = crate::request_policy::insert_csp_meta(input, &self.meta);
                state.pending.extend(head);
                state.inserted = true;
            }
            if let Some(read) = data_in_read {
                *read = input.len();
            }
            let mut written = 0;
            if let Some(out) = data_out {
                written = out.len().min(state.pending.len());
                for (slot, byte) in out.iter_mut().zip(state.pending.drain(..written)) {
                    *slot = byte;
                }
            }
            if let Some(count) = data_out_written {
                *count = written;
            }
            if state.pending.is_empty() {
                ResponseFilterStatus::DONE
            } else {
                ResponseFilterStatus::NEED_MORE_DATA
            }
        }
    }
}

// Drops a document's body: a policy view's XML documents, which could run script without the
// view's Content-Security-Policy, load empty.
wrap_response_filter! {
    pub(crate) struct BlankFilter {}

    impl ResponseFilter {
        fn init_filter(&self) -> c_int {
            1
        }

        fn filter(
            &self,
            data_in: Option<&mut Vec<u8>>,
            data_in_read: Option<&mut usize>,
            _data_out: Option<&mut Vec<u8>>,
            data_out_written: Option<&mut usize>,
        ) -> ResponseFilterStatus {
            if let Some(read) = data_in_read {
                *read = data_in.map_or(0, |data| data.len());
            }
            if let Some(count) = data_out_written {
                *count = 0;
            }
            ResponseFilterStatus::DONE
        }
    }
}

/// The filter a policy view puts on a document `request` loads in a frame: an HTML document gets
/// the view's Content-Security-Policy, and an XML document, which could run script without it,
/// loads empty.
fn document_filter(
    policy: Option<&dyn crate::RequestPolicy>,
    request: &Request,
    response: &Response,
) -> Option<ResponseFilter> {
    use crate::request_policy::{DocumentTreatment, csp_meta, document_csp, document_treatment};

    let policy = policy?;
    if !matches!(
        resource_class(request.resource_type()),
        ResourceClass::MainFrame | ResourceClass::SubFrame
    ) {
        return None;
    }
    let mime = CefString::from(&response.mime_type()).to_string();
    match document_treatment(&mime) {
        DocumentTreatment::InjectCsp => Some(CspFilter::new(
            csp_meta(&document_csp(policy)),
            Arc::new(Mutex::new(CspFilterState::default())),
        )),
        DocumentTreatment::Blank => {
            super::view::trace(&format!("document blanked {mime}"));
            Some(BlankFilter::new())
        }
        DocumentTreatment::Leave => None,
    }
}

wrap_resource_request_handler! {
    struct ToolbarResourceHandler {
        slot: ToolbarResponseSlot,
        document: bool,
        // Whether the response may carry toolbar data (a document or fetch/XHR).
        toolbar: bool,
        policy: super::view::SharedRequestPolicy,
    }

    impl ResourceRequestHandler {
        // CEF's default for this method is `ReturnValue::CANCEL` (the zero value), which would
        // abort every request this handler is attached to. Let each one go ahead, unless the
        // view's policy refuses it: then it is cancelled here, before it leaves.
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            match (self.policy.as_deref(), request) {
                (None, _) => ReturnValue::CONTINUE,
                (Some(policy), Some(request)) if admit(Some(policy), request) => {
                    ReturnValue::CONTINUE
                }
                (Some(_), _) => ReturnValue::CANCEL,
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
            if let (Some(policy), Some(request)) = (self.policy.as_deref(), request) {
                hold_redirect(Some(policy), request, new_url);
            }
        }

        fn resource_response_filter(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
        ) -> Option<ResponseFilter> {
            document_filter(self.policy.as_deref(), request?, response?)
        }

        fn on_resource_response(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
        ) -> c_int {
            if !self.toolbar {
                return 0;
            }
            let (Some(request), Some(response)) = (request, response) else {
                return 0;
            };
            let full = header(response, "x-toolbar");
            let summary = header(response, "x-toolbar-summary");
            // The page's own request has no toolbar headers: nothing to say.
            if full.is_none() && summary.is_none() && !self.document {
                return 0;
            }
            let callback = self.slot.lock().ok().and_then(|slot| slot.clone());
            if let Some(callback) = callback {
                callback(ToolbarResponse {
                    document: self.document,
                    method: CefString::from(&request.method()).to_string(),
                    url: CefString::from(&request.url()).to_string(),
                    full,
                    summary,
                });
            }
            0
        }
    }
}

wrap_request_handler! {
    pub(crate) struct ToolbarRequestHandler {
        slot: ToolbarResponseSlot,
        open_tab: super::view::OpenTabSlot,
        navigation_origin: super::view::NavigationOriginSlot,
        policy: super::view::SharedRequestPolicy,
        signals: super::view::HostSignalSlot,
    }

    impl RequestHandler {
        // Cmd-click and middle-click on an ordinary link arrive here, not in `on_before_popup`:
        // a tab request becomes a Conn tab, and the page does not navigate.
        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: c_int,
        ) -> c_int {
            let url = target_url.map(CefString::to_string).unwrap_or_default();
            let decision = crate::popup::open_url_from_tab(
                super::view::popup_disposition(target_disposition),
                &url,
                user_gesture == 1,
            );
            super::view::offer_tab(&self.open_tab, decision)
        }

        // Every navigation the browser process is about to start, redirects included. A view
        // held to one origin cancels a main-frame load off it here, before it commits.
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            user_gesture: c_int,
            is_redirect: c_int,
        ) -> c_int {
            let main_frame = frame.is_some_and(|f| f.is_main() == 1);
            let Some(request) = request else {
                return 0;
            };
            let url = CefString::from(&request.url()).to_string();
            if main_frame {
                super::view::trace(&crate::load_trace::before_browse(
                    &url,
                    user_gesture,
                    is_redirect,
                ));
            }
            let origin = self
                .navigation_origin
                .lock()
                .ok()
                .and_then(|origin| origin.clone());
            let decision = crate::popup::before_browse(
                origin.as_deref(),
                self.policy.as_deref(),
                &url,
                main_frame,
                user_gesture == 1,
                is_redirect == 1,
            );
            super::view::offer_tab(&self.open_tab, decision)
        }

        // A crashed or killed renderer ends every load that was waiting on it.
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            status: TerminationStatus,
            error_code: c_int,
            error_string: Option<&CefString>,
        ) {
            super::view::trace(&format!(
                "on_render_process_terminated status={status:?} code={error_code} text={:?}",
                error_string.map(ToString::to_string).unwrap_or_default()
            ));
            // Only host pages listen: their registry closes the page and fails its scripts.
            let sink = self.signals.lock().ok().and_then(|slot| slot.clone());
            if let Some(sink) = sink {
                sink(crate::host_page::HostSignal::RendererGone {
                    status: crate::host_page::RendererTermination::from_raw(status.get_raw()),
                });
            }
        }

        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _is_navigation: c_int,
            _is_download: c_int,
            _request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut c_int>,
        ) -> Option<ResourceRequestHandler> {
            // Only documents and fetch/XHR carry the toolbar: in a view without a policy,
            // images, scripts and the rest never reach the handler. A policy view's handler sees
            // every request, to refuse it before it leaves.
            let kind = request?.resource_type();
            let document = kind == ResourceType::MAIN_FRAME;
            let toolbar = document || kind == ResourceType::XHR;
            (toolbar || self.policy.is_some()).then(|| {
                ToolbarResourceHandler::new(self.slot.clone(), document, toolbar, self.policy.clone())
            })
        }
    }
}
