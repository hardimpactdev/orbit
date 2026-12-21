//! In-process Chrome DevTools Protocol (CDP), JavaScript dialog, and file chooser bridge types
//! exposed by [`crate::BrowserView`] for desktop tab automation.
//!
//! One browser has one in-process DevTools session (`send_dev_tools_message` and a
//! `DevToolsMessageObserver`), and two kinds of client share it:
//!
//! - **Calls** ([`CdpHandle::send`]): automation commands answered with their `result` or error
//!   message. Their events reach [`CdpHandle::add_event_listener`] as `(method, params)`.
//! - **Raw clients** ([`CdpHandle::send_raw`]): whole CDP envelopes from another protocol client,
//!   such as an offscreen DevTools frontend. Every request gets an upstream id from the same
//!   allocator as calls, so ids a raw client picks itself can never collide with automation's or
//!   with another raw client's; its reply comes back as the complete envelope (`sessionId` and
//!   structured `error` included) with the client's own id restored. Raw clients see whole event
//!   envelopes through [`CdpHandle::add_raw_event_listener`]. Each raw client is an *owner*:
//!   [`CdpHandle::discard_owner`] forgets its pending requests without answering them, so a
//!   late reply can never reach a client that was torn down (or its successor).

use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Pending JavaScript dialog (`alert`, `confirm`, `prompt`, or `beforeunload`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsDialogInfo {
    /// `"alert"`, `"confirm"`, `"prompt"`, or `"beforeunload"`.
    pub dialog_type: String,
    pub message: String,
    pub default_value: String,
}

/// Pending `<input type="file">` chooser intercepted for an agent action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChooserInfo {
    pub multiple: bool,
    pub accept: String,
}

/// Callback invoked when a CDP method call finishes.
pub type CdpReply = Box<dyn FnOnce(Result<Value, String>) + Send + 'static>;

/// Callback invoked with a raw client's complete reply envelope, its own `id` restored.
pub type RawCdpReply = Box<dyn FnOnce(Value) + Send + 'static>;

/// Callback invoked for each CDP event `(method, params)`.
pub type CdpEventListener = Arc<dyn Fn(&str, &Value) + Send + Sync + 'static>;

/// Callback invoked with each complete CDP event envelope (`method`, `params`, `sessionId`).
pub type RawCdpEventListener = Arc<dyn Fn(&Value) + Send + Sync + 'static>;

/// Callback invoked when a JS dialog or file chooser state changes.
pub type DialogChangeListener = Arc<dyn Fn() + Send + Sync + 'static>;

/// Work to run on the browser UI thread.
pub(crate) type UiTask = Box<dyn FnOnce() + Send>;

/// Sends a CDP message from the UI thread.
pub(crate) type CdpDispatch = Arc<dyn Fn(&[u8]) -> Result<(), &'static str> + Send + Sync>;

/// A request waiting for its reply.
enum Pending {
    /// An automation call.
    Call(CdpReply),
    /// A raw client's request, under the id it chose.
    Raw {
        owner: u64,
        original: Value,
        session: Option<Value>,
        reply: RawCdpReply,
    },
}

impl Pending {
    fn fail(self, reason: &str) {
        match self {
            Self::Call(reply) => reply(Err(reason.to_owned())),
            Self::Raw {
                original,
                session,
                reply,
                ..
            } => reply(error_envelope(original, session, reason)),
        }
    }
}

/// A CDP error reply to a raw client's request.
fn error_envelope(id: Value, session: Option<Value>, reason: &str) -> Value {
    let mut envelope = serde_json::json!({
        "id": id,
        "error": { "code": -32000, "message": reason },
    });
    if let Some(session) = session {
        envelope["sessionId"] = session;
    }
    envelope
}

/// Shared state tracking pending CDP replies and event listeners for one [`crate::BrowserView`].
pub(crate) struct CdpCore {
    next_id: i32,
    pending: HashMap<i32, Pending>,
    listeners: Vec<(u64, CdpEventListener)>,
    raw_listeners: Vec<(u64, RawCdpEventListener)>,
    next_listener_id: u64,
    next_owner: u64,
    pub(crate) closed: bool,
}

impl Default for CdpCore {
    fn default() -> Self {
        Self {
            next_id: 1,
            pending: HashMap::new(),
            listeners: Vec::new(),
            raw_listeners: Vec::new(),
            next_listener_id: 1,
            next_owner: 1,
            closed: false,
        }
    }
}

impl CdpCore {
    /// The next upstream request id: positive (id `0` is fire-and-forget) and not pending.
    fn allocate(&mut self, pending: Pending) -> i32 {
        let mut id = self.next_id;
        while self.pending.contains_key(&id) {
            id = id.checked_add(1).unwrap_or(1);
        }
        self.next_id = id.checked_add(1).unwrap_or(1);
        self.pending.insert(id, pending);
        id
    }

    /// Routes a raw CDP JSON message delivered by CEF's `DevToolsMessageObserver`.
    pub(crate) fn on_message(&mut self, bytes: &[u8]) {
        let Ok(mut value) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if let Some(id) = value.get("id").and_then(Value::as_i64) {
            // Replies to ids nobody waits for (fire-and-forget `0`, discarded owners) are dropped.
            let pending = i32::try_from(id)
                .ok()
                .and_then(|id| self.pending.remove(&id));
            match pending {
                Some(Pending::Call(reply)) => {
                    if let Some(error) = value.get("error") {
                        let msg = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("CDP command failed")
                            .to_owned();
                        reply(Err(msg));
                    } else {
                        reply(Ok(value.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
                Some(Pending::Raw {
                    original, reply, ..
                }) => {
                    value["id"] = original;
                    reply(value);
                }
                None => {}
            }
            return;
        }
        if let Some(method) = value.get("method").and_then(Value::as_str) {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            let listeners: Vec<CdpEventListener> =
                self.listeners.iter().map(|(_, cb)| cb.clone()).collect();
            for cb in listeners {
                cb(method, &params);
            }
            let raw: Vec<RawCdpEventListener> = self
                .raw_listeners
                .iter()
                .map(|(_, cb)| cb.clone())
                .collect();
            for cb in raw {
                cb(&value);
            }
        }
    }

    /// Fails all pending CDP calls (called on detach or view close). Raw clients get an error
    /// envelope for each of their requests.
    pub(crate) fn fail_pending(&mut self, reason: &str) {
        for (_, pending) in self.pending.drain() {
            pending.fail(reason);
        }
    }

    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.fail_pending("Browser view closed.");
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Sends one CDP command `(method, params)` for a [`CdpHandle::with_transport`] channel and
/// answers `reply` exactly once, on any thread.
pub type CdpTransport = Arc<dyn Fn(String, Value, CdpReply) + Send + Sync + 'static>;

/// Feeds events into a [`CdpHandle::with_transport`] channel, and closes it.
#[derive(Clone)]
pub struct CdpEventSink {
    core: Arc<Mutex<CdpCore>>,
}

impl fmt::Debug for CdpEventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpEventSink").finish_non_exhaustive()
    }
}

impl CdpEventSink {
    /// Hands one CDP event to the channel's listeners.
    pub fn deliver(&self, method: &str, params: &Value) {
        let envelope = serde_json::json!({ "method": method, "params": params });
        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            return;
        };
        if let Ok(mut core) = self.core.lock() {
            core.on_message(&bytes);
        }
    }

    /// Closes the channel: every pending call fails and later calls fail at once.
    pub fn close(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.close();
        }
    }
}

/// Runs a transport channel's work where it is asked for: the transport itself leaves the
/// calling thread.
fn run_now(task: UiTask) -> bool {
    task();
    true
}

/// Thread-safe handle to a [`crate::BrowserView`]'s in-process CDP channel.
///
/// Can be cloned and used from background Tokio tasks; requests are marshaled onto CEF's UI
/// thread automatically.
#[derive(Clone)]
pub struct CdpHandle {
    core: Arc<Mutex<CdpCore>>,
    run_on_ui: fn(UiTask) -> bool,
    dispatch: CdpDispatch,
}

impl fmt::Debug for CdpHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpHandle").finish_non_exhaustive()
    }
}

impl CdpHandle {
    #[cfg(any(all(target_os = "macos", feature = "cef"), test))]
    pub(crate) fn new(
        core: Arc<Mutex<CdpCore>>,
        run_on_ui: fn(UiTask) -> bool,
        dispatch: CdpDispatch,
    ) -> Self {
        Self {
            core,
            run_on_ui,
            dispatch,
        }
    }

    /// A channel whose commands go through `transport` instead of an in-process DevTools
    /// session, such as a page of the persistent CEF host. Its events come from the returned
    /// [`CdpEventSink`]. Raw clients' envelopes travel as their `method` and `params`.
    #[must_use]
    pub fn with_transport(transport: CdpTransport) -> (Self, CdpEventSink) {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let reply_core = Arc::clone(&core);
        let dispatch: CdpDispatch = Arc::new(move |bytes: &[u8]| {
            let message: Value =
                serde_json::from_slice(bytes).map_err(|_| "Malformed CDP request.")?;
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            let method = message
                .get("method")
                .and_then(Value::as_str)
                .ok_or("Malformed CDP request.")?
                .to_owned();
            let params = message
                .get("params")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let core = Arc::clone(&reply_core);
            transport(
                method,
                params,
                Box::new(move |result| {
                    let envelope = match result {
                        Ok(result) => serde_json::json!({ "id": id, "result": result }),
                        Err(message) => serde_json::json!({
                            "id": id,
                            "error": { "code": -32000, "message": message },
                        }),
                    };
                    if let (Ok(bytes), Ok(mut core)) = (serde_json::to_vec(&envelope), core.lock())
                    {
                        core.on_message(&bytes);
                    }
                }),
            );
            Ok(())
        });
        let sink = CdpEventSink {
            core: Arc::clone(&core),
        };
        (
            Self {
                core,
                run_on_ui: run_now,
                dispatch,
            },
            sink,
        )
    }

    /// Sends one CDP command (`method`, `params`) and delivers its result to `reply`.
    pub fn send(&self, method: &str, params: Value, reply: CdpReply) {
        let id = {
            let Ok(mut core) = self.core.lock() else {
                reply(Err("CDP state lock poisoned.".to_owned()));
                return;
            };
            if core.closed {
                reply(Err("Browser view is closed.".to_owned()));
                return;
            }
            core.allocate(Pending::Call(reply))
        };
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        self.dispatch_pending(id, &payload);
    }

    /// A fresh owner id for a raw client (see [`Self::send_raw`]).
    #[must_use]
    pub fn new_raw_owner(&self) -> u64 {
        let Ok(mut core) = self.core.lock() else {
            return 0;
        };
        let owner = core.next_owner;
        core.next_owner = core.next_owner.saturating_add(1);
        owner
    }

    /// Sends one complete CDP request envelope of the raw client `owner` (an object with `id` and
    /// `method`, and optionally `params` and `sessionId`). The envelope goes upstream under a
    /// fresh id; `reply` gets the complete reply envelope with the client's own `id` restored, or
    /// an error envelope when the request cannot be sent. A malformed envelope is answered with
    /// an error envelope at once (or dropped when it has no `id` to answer). Returns the upstream
    /// id the request travels under, if it was accepted.
    pub fn send_raw(&self, owner: u64, mut message: Value, reply: RawCdpReply) -> Option<i32> {
        let original = message.get("id").cloned();
        let session = message.get("sessionId").cloned();
        let well_formed = message.is_object()
            && message.get("method").is_some_and(Value::is_string)
            && original.as_ref().is_some_and(|id| !id.is_null());
        let Some(original) = original.filter(|_| well_formed) else {
            if let Some(original) = message.get("id").cloned() {
                reply(error_envelope(original, session, "Malformed CDP request."));
            }
            return None;
        };
        let id = {
            let Ok(mut core) = self.core.lock() else {
                reply(error_envelope(
                    original,
                    session,
                    "CDP state lock poisoned.",
                ));
                return None;
            };
            if core.closed {
                reply(error_envelope(original, session, "Browser view is closed."));
                return None;
            }
            core.allocate(Pending::Raw {
                owner,
                original,
                session,
                reply,
            })
        };
        message["id"] = Value::from(id);
        self.dispatch_pending(id, &message);
        Some(id)
    }

    /// Forgets every pending request of the raw client `owner` without answering it: replies
    /// that arrive later are dropped.
    pub fn discard_owner(&self, owner: u64) {
        let discarded: Vec<Pending> = {
            let Ok(mut core) = self.core.lock() else {
                return;
            };
            let ids: Vec<i32> = core
                .pending
                .iter()
                .filter(|(_, p)| matches!(p, Pending::Raw { owner: o, .. } if *o == owner))
                .map(|(id, _)| *id)
                .collect();
            ids.iter()
                .filter_map(|id| core.pending.remove(id))
                .collect()
        };
        // Dropped outside the lock: a reply closure may own state that locks it again.
        drop(discarded);
    }

    /// How many requests of the raw client `owner` are pending.
    #[must_use]
    pub fn pending_for_owner(&self, owner: u64) -> usize {
        self.core.lock().map_or(0, |core| {
            core.pending
                .values()
                .filter(|p| matches!(p, Pending::Raw { owner: o, .. } if *o == owner))
                .count()
        })
    }

    fn dispatch_pending(&self, id: i32, payload: &Value) {
        let bytes = match serde_json::to_vec(payload) {
            Ok(b) => b,
            Err(err) => {
                self.fail_request(id, &format!("Failed to encode CDP message: {err}"));
                return;
            }
        };
        let handle = self.clone();
        let accepted = (self.run_on_ui)(Box::new(move || {
            // A detach, close or discard may have removed this request while its UI task was
            // queued.
            if handle
                .core
                .lock()
                .is_ok_and(|core| core.pending.contains_key(&id))
                && let Err(reason) = (handle.dispatch)(&bytes)
            {
                handle.fail_request(id, reason);
            }
        }));
        if !accepted {
            self.fail_request(id, "CEF could not post the CDP task to the UI thread.");
        }
    }

    fn fail_request(&self, id: i32, reason: &str) {
        let pending = self
            .core
            .lock()
            .ok()
            .and_then(|mut core| core.pending.remove(&id));
        if let Some(pending) = pending {
            pending.fail(reason);
        }
    }

    /// Registers a listener for CDP events and returns its unsubscribe id.
    #[must_use]
    pub fn add_event_listener(&self, listener: CdpEventListener) -> u64 {
        let Ok(mut core) = self.core.lock() else {
            return 0;
        };
        let id = core.next_listener_id;
        core.next_listener_id = core.next_listener_id.saturating_add(1);
        core.listeners.push((id, listener));
        id
    }

    /// Registers a listener for complete CDP event envelopes and returns its unsubscribe id
    /// (shared with [`Self::remove_event_listener`]).
    #[must_use]
    pub fn add_raw_event_listener(&self, listener: RawCdpEventListener) -> u64 {
        let Ok(mut core) = self.core.lock() else {
            return 0;
        };
        let id = core.next_listener_id;
        core.next_listener_id = core.next_listener_id.saturating_add(1);
        core.raw_listeners.push((id, listener));
        id
    }

    /// Removes a previously registered CDP event listener (either kind).
    pub fn remove_event_listener(&self, listener_id: u64) {
        let removed = self.core.lock().map(|mut core| {
            let listeners = std::mem::take(&mut core.listeners);
            let raw = std::mem::take(&mut core.raw_listeners);
            let (gone, kept): (Vec<_>, Vec<_>) = listeners
                .into_iter()
                .partition(|(id, _)| *id == listener_id);
            let (raw_gone, raw_kept): (Vec<_>, Vec<_>) =
                raw.into_iter().partition(|(id, _)| *id == listener_id);
            core.listeners = kept;
            core.raw_listeners = raw_kept;
            (gone, raw_gone)
        });
        // Dropped outside the lock, like discarded replies.
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_now(task: UiTask) -> bool {
        task();
        true
    }

    fn send(handle: &CdpHandle) -> std::sync::mpsc::Receiver<Result<Value, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        handle.send(
            "Page.getLayoutMetrics",
            serde_json::json!({}),
            Box::new(move |result| {
                tx.send(result).expect("receiver");
            }),
        );
        rx
    }

    #[test]
    fn rejected_ui_task_completes_the_request_without_sending() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let handle = CdpHandle::new(
            core.clone(),
            |_| false,
            Arc::new(|_| panic!("task was rejected")),
        );
        let reply = send(&handle);
        assert_eq!(core.lock().expect("lock").pending_len(), 0);
        assert_eq!(
            reply.try_recv().expect("immediate reply"),
            Err("CEF could not post the CDP task to the UI thread.".into())
        );
    }

    #[test]
    fn send_failure_completes_only_the_failed_request() {
        for reason in [
            "CEF browser host is unavailable for CDP.",
            "CEF rejected the DevTools message.",
        ] {
            let core = Arc::new(Mutex::new(CdpCore::default()));
            let calls = AtomicUsize::new(0);
            let handle = CdpHandle::new(
                core.clone(),
                run_now,
                Arc::new(move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                        Err(reason)
                    } else {
                        Ok(())
                    }
                }),
            );
            let first = send(&handle);
            assert_eq!(
                send(&handle).try_recv().expect("immediate reply"),
                Err(reason.into())
            );
            let third = send(&handle);
            let mut core = core.lock().expect("lock");
            assert!(!core.pending.contains_key(&2));
            core.on_message(br#"{"id":1,"result":"first"}"#);
            core.on_message(br#"{"id":3,"result":"third"}"#);
            assert_eq!(
                first.try_recv().expect("first reply"),
                Ok(Value::from("first"))
            );
            assert_eq!(
                third.try_recv().expect("next reply"),
                Ok(Value::from("third"))
            );
        }
    }

    #[test]
    fn detach_fails_queued_calls_and_allows_the_next_send_until_close() {
        thread_local! {
            static QUEUED: std::cell::Cell<Option<UiTask>> = const { std::cell::Cell::new(None) };
        }
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let handle = CdpHandle::new(
            core.clone(),
            |task| {
                QUEUED.set(Some(task));
                true
            },
            Arc::new(|bytes| {
                let message: Value = serde_json::from_slice(bytes).expect("CDP message");
                assert_eq!(
                    message["id"], 2,
                    "only the request after detach should reach CEF"
                );
                Ok(())
            }),
        );
        let interrupted = send(&handle);
        core.lock()
            .expect("lock")
            .fail_pending("DevTools agent detached.");
        assert_eq!(
            interrupted.try_recv().expect("detach reply"),
            Err("DevTools agent detached.".into())
        );
        QUEUED.take().expect("queued before detach")();

        let next = send(&handle);
        QUEUED.take().expect("queued after detach")();
        core.lock()
            .expect("lock")
            .on_message(br#"{"id":2,"result":"ok"}"#);
        assert_eq!(
            next.try_recv().expect("reply after detach"),
            Ok(Value::from("ok"))
        );

        core.lock().expect("lock").close();
        assert_eq!(
            send(&handle).try_recv().expect("close reply"),
            Err("Browser view is closed.".into())
        );
        assert!(QUEUED.take().is_none());
    }

    #[test]
    fn cdp_core_routes_results_errors_and_events() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sent_clone = sent.clone();
        let handle = CdpHandle::new(
            core.clone(),
            run_now,
            Arc::new(move |bytes| {
                sent_clone.lock().expect("lock").push(bytes.to_vec());
                Ok(())
            }),
        );

        let ok_result = Arc::new(Mutex::new(None::<Result<Value, String>>));
        let ok_clone = ok_result.clone();
        handle.send(
            "Runtime.evaluate",
            serde_json::json!({ "expression": "1+1" }),
            Box::new(move |res| {
                *ok_clone.lock().expect("lock") = Some(res);
            }),
        );

        let err_result = Arc::new(Mutex::new(None::<Result<Value, String>>));
        let err_clone = err_result.clone();
        handle.send(
            "Page.bad",
            serde_json::json!({}),
            Box::new(move |res| {
                *err_clone.lock().expect("lock") = Some(res);
            }),
        );

        let event_count = Arc::new(AtomicUsize::new(0));
        let ev_clone = event_count.clone();
        let listener_id = handle.add_event_listener(Arc::new(move |method, _| {
            if method == "Page.loadEventFired" {
                ev_clone.fetch_add(1, Ordering::SeqCst);
            }
        }));

        assert_eq!(sent.lock().expect("lock").len(), 2, "two CDP calls sent");

        {
            let mut guard = core.lock().expect("lock");
            guard.on_message(br#"{"id":1,"result":{"value":2}}"#);
            guard.on_message(br#"{"id":2,"error":{"code":-32601,"message":"not found"}}"#);
            guard.on_message(br#"{"method":"Page.loadEventFired","params":{"timestamp":1.0}}"#);
        }

        assert_eq!(
            *ok_result.lock().expect("lock"),
            Some(Ok(serde_json::json!({"value": 2}))),
            "result routed by id"
        );
        assert_eq!(
            *err_result.lock().expect("lock"),
            Some(Err("not found".to_owned())),
            "error routed by id"
        );
        assert_eq!(
            event_count.load(Ordering::SeqCst),
            1,
            "CDP event delivered to listener"
        );

        handle.remove_event_listener(listener_id);
        {
            let mut guard = core.lock().expect("lock");
            guard.on_message(br#"{"method":"Page.loadEventFired","params":{"timestamp":2.0}}"#);
        }
        assert_eq!(
            event_count.load(Ordering::SeqCst),
            1,
            "removed listener stops receiving events"
        );
    }

    fn recording_dispatch() -> (Arc<Mutex<Vec<Value>>>, CdpDispatch) {
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = sent.clone();
        (
            sent,
            Arc::new(move |bytes| {
                sink.lock()
                    .expect("lock")
                    .push(serde_json::from_slice(bytes).expect("CDP message"));
                Ok(())
            }),
        )
    }

    fn raw_slot() -> (Arc<Mutex<Vec<Value>>>, impl Fn() -> RawCdpReply) {
        let got = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = got.clone();
        (got, move || {
            let sink = sink.clone();
            Box::new(move |envelope| sink.lock().expect("lock").push(envelope)) as RawCdpReply
        })
    }

    #[test]
    fn raw_and_automation_requests_with_the_same_ids_never_cross() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let (sent, dispatch) = recording_dispatch();
        let handle = CdpHandle::new(core.clone(), run_now, dispatch);
        let frontend = handle.new_raw_owner();
        let other = handle.new_raw_owner();
        assert_ne!(frontend, other, "owners are distinct");
        let (frontend_got, frontend_reply) = raw_slot();
        let (other_got, other_reply) = raw_slot();

        // Automation takes upstream id 1; both raw clients also call their request id 1.
        let automation = send(&handle);
        let _ = handle.send_raw(
            frontend,
            serde_json::json!({"id": 1, "method": "DOM.getDocument", "params": {}}),
            frontend_reply(),
        );
        let _ = handle.send_raw(
            other,
            serde_json::json!({"id": 1, "method": "Runtime.evaluate", "sessionId": "S1",
                "params": {"expression": "1"}}),
            other_reply(),
        );
        let upstream: Vec<i64> = sent
            .lock()
            .expect("lock")
            .iter()
            .map(|m| m["id"].as_i64().expect("id"))
            .collect();
        assert_eq!(
            upstream,
            [1, 2, 3],
            "every request gets its own upstream id"
        );
        assert_eq!(
            sent.lock().expect("lock")[2]["sessionId"],
            "S1",
            "the session travels upstream unchanged"
        );

        let mut guard = core.lock().expect("lock");
        // Replies in reverse order, one a structured error with a session.
        guard.on_message(
            br#"{"id":3,"sessionId":"S1","error":{"code":-32000,"message":"boom","data":"d"}}"#,
        );
        guard.on_message(br#"{"id":2,"result":{"root":{"nodeId":1}}}"#);
        guard.on_message(br#"{"id":1,"result":{"automation":true}}"#);
        drop(guard);

        assert_eq!(
            automation.try_recv().expect("automation reply"),
            Ok(serde_json::json!({"automation": true})),
            "automation gets only its own reply"
        );
        assert_eq!(
            *frontend_got.lock().expect("lock"),
            vec![serde_json::json!({"id": 1, "result": {"root": {"nodeId": 1}}})],
            "the frontend gets its own complete envelope under its own id"
        );
        assert_eq!(
            *other_got.lock().expect("lock"),
            vec![serde_json::json!({"id": 1, "sessionId": "S1",
                "error": {"code": -32000, "message": "boom", "data": "d"}})],
            "a structured error and its session survive"
        );
    }

    #[test]
    fn raw_events_keep_their_envelope_and_discarded_owners_get_nothing() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let (_sent, dispatch) = recording_dispatch();
        let handle = CdpHandle::new(core.clone(), run_now, dispatch);
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = events.clone();
        let listener = handle.add_raw_event_listener(Arc::new(move |envelope| {
            sink.lock().expect("lock").push(envelope.clone());
        }));
        let plain = Arc::new(AtomicUsize::new(0));
        let plain_sink = plain.clone();
        let _plain = handle.add_event_listener(Arc::new(move |_, _| {
            plain_sink.fetch_add(1, Ordering::SeqCst);
        }));
        core.lock().expect("lock").on_message(
            br#"{"method":"Target.attachedToTarget","sessionId":"S2","params":{"x":1}}"#,
        );
        assert_eq!(
            *events.lock().expect("lock"),
            vec![serde_json::json!({"method": "Target.attachedToTarget",
                "sessionId": "S2", "params": {"x": 1}})]
        );
        assert_eq!(
            plain.load(Ordering::SeqCst),
            1,
            "automation listeners still see it"
        );
        handle.remove_event_listener(listener);

        let owner = handle.new_raw_owner();
        let (got, reply) = raw_slot();
        let _ = handle.send_raw(
            owner,
            serde_json::json!({"id": 7, "method": "DOM.enable"}),
            reply(),
        );
        assert_eq!(handle.pending_for_owner(owner), 1);
        handle.discard_owner(owner);
        assert_eq!(handle.pending_for_owner(owner), 0);
        core.lock()
            .expect("lock")
            .on_message(br#"{"id":1,"result":{}}"#);
        assert!(
            got.lock().expect("lock").is_empty(),
            "a stale reply never reaches a discarded owner"
        );
    }

    #[test]
    fn raw_requests_fail_with_error_envelopes() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let handle = CdpHandle::new(core.clone(), |_| false, Arc::new(|_| Ok(())));
        let owner = handle.new_raw_owner();
        let (got, reply) = raw_slot();
        let _ = handle.send_raw(
            owner,
            serde_json::json!({"id": 4, "method": "DOM.enable", "sessionId": "S"}),
            reply(),
        );
        assert_eq!(
            handle.send_raw(owner, serde_json::json!({"id": 5}), reply()),
            None
        );
        assert_eq!(
            handle.send_raw(owner, serde_json::json!({"method": "X.y"}), reply()),
            None
        );
        let got = got.lock().expect("lock");
        assert_eq!(got.len(), 2, "an envelope without an id cannot be answered");
        assert_eq!(got[0]["id"], 4);
        assert_eq!(got[0]["sessionId"], "S");
        assert_eq!(
            got[0]["error"]["message"],
            "CEF could not post the CDP task to the UI thread."
        );
        assert_eq!(got[1]["id"], 5);
        assert_eq!(got[1]["error"]["message"], "Malformed CDP request.");
        assert_eq!(core.lock().expect("lock").pending_len(), 0);
    }

    #[test]
    fn closing_fails_raw_requests_with_their_own_ids() {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let (_sent, dispatch) = recording_dispatch();
        let handle = CdpHandle::new(core.clone(), run_now, dispatch);
        let owner = handle.new_raw_owner();
        let (got, reply) = raw_slot();
        let _ = handle.send_raw(
            owner,
            serde_json::json!({"id": "a", "method": "DOM.enable"}),
            reply(),
        );
        core.lock().expect("lock").close();
        assert_eq!(
            *got.lock().expect("lock"),
            vec![serde_json::json!({"id": "a",
                "error": {"code": -32000, "message": "Browser view closed."}})]
        );
    }
}
