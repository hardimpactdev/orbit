//! Offscreen DevTools for host pages (`crate::host_page`): the bridge between a DevTools
//! companion's frontend and the inspected page's in-process DevTools session, and the arithmetic
//! of Inspect.
//!
//! Pinned CEF refuses `show_dev_tools` for a windowless browser, and a native DevTools window is
//! what the host must never open. Instead the companion is one more offscreen browser on Chromium's
//! bundled frontend ([`crate::host_page::DEVTOOLS_FRONTEND_URL`]), and [`DevToolsBridge`] carries
//! its protocol traffic in process:
//!
//! - **Frontend to page.** Every message the frontend sends (`InspectorFrontendHost
//!   .sendMessageToBackend`, rerouted in its renderer) goes to the inspected page's DevTools
//!   session as a raw client of [`CdpHandle::send_raw`]: it gets a fresh upstream id, so the
//!   frontend's ids never collide with automation's, and its reply comes back to the frontend as
//!   the complete envelope under its own id (`sessionId` and structured errors included).
//! - **Page to frontend.** Every event of the session reaches the frontend as its complete
//!   envelope (`DevToolsAPI.dispatchMessage`).
//! - **Teardown.** [`DevToolsBridge::close`] (and dropping the bridge) stops both directions and
//!   discards the frontend's pending requests, so a late reply never reaches a closed frontend or
//!   a companion opened after it.
//!
//! The frontend and automation share the page's one session, so emulation the frontend sets
//! (`Emulation.*`, the device toolbar) outlives its controller unless reset: the bridge remembers
//! it ([`DevToolsBridge::emulation_overridden`]) for the host's takeover cleanup.

use crate::cdp::CdpHandle;
use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// How many frontend requests a bridge remembers for [`DevToolsBridge::records`].
const MAX_RECORDS: usize = 512;

/// Sends one CDP envelope (JSON text) to the frontend; `false` when it cannot be delivered.
pub type FrontendSink = Box<dyn Fn(String) -> bool + Send + Sync>;

/// How a frontend request ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeOutcome {
    /// The page answered with a result.
    Ok,
    /// The page (or the bridge) answered with an error.
    Error {
        /// The CDP error code.
        code: i64,
        /// The CDP error message.
        message: String,
    },
}

/// One request the frontend sent through the bridge.
#[derive(Clone, Debug, PartialEq)]
pub struct BridgeRecord {
    /// The bridge's sequence number for it.
    pub seq: u64,
    /// The CDP method.
    pub method: String,
    /// The id the frontend chose.
    pub frontend_id: Value,
    /// The id it travelled under to the page.
    pub upstream_id: Option<i32>,
    /// The target session it named, if any.
    pub session: Option<String>,
    /// Its answer, once the frontend got one.
    pub outcome: Option<BridgeOutcome>,
}

/// Counters of one bridge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgeStats {
    /// Requests the frontend sent.
    pub requests: u64,
    /// Replies the frontend received.
    pub replies: u64,
    /// Events the frontend received.
    pub events: u64,
    /// Events the host delivered itself ([`DevToolsBridge::deliver_event`]).
    pub delivered: u64,
    /// Messages the frontend could not be handed (its renderer was gone).
    pub undelivered: u64,
}

#[derive(Default)]
struct State {
    alive: bool,
    listener: Option<u64>,
    next_seq: u64,
    stats: BridgeStats,
    records: VecDeque<BridgeRecord>,
    /// Methods the page answered successfully at least once.
    succeeded: BTreeSet<String>,
    /// `Emulation.*` methods the frontend sent since the last reset.
    emulation: BTreeSet<String>,
}

struct Inner {
    inspected: CdpHandle,
    owner: u64,
    to_frontend: FrontendSink,
    state: Mutex<State>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn forward(&self, envelope: &Value) -> bool {
        let delivered = serde_json::to_string(envelope).is_ok_and(|text| (self.to_frontend)(text));
        if !delivered {
            lock(&self.state).stats.undelivered += 1;
        }
        delivered
    }

    fn reply(&self, seq: u64, envelope: &Value) {
        {
            let mut state = lock(&self.state);
            if !state.alive {
                return;
            }
            state.stats.replies += 1;
            let outcome = match envelope.get("error") {
                Some(error) => BridgeOutcome::Error {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                },
                None => BridgeOutcome::Ok,
            };
            let mut method = None;
            if let Some(record) = state.records.iter_mut().find(|r| r.seq == seq) {
                if outcome == BridgeOutcome::Ok && record.session.is_none() {
                    method = Some(record.method.clone());
                }
                record.outcome = Some(outcome);
            }
            if let Some(method) = method {
                state.succeeded.insert(method);
            }
        }
        self.forward(envelope);
    }

    fn event(&self, envelope: &Value) {
        {
            let mut state = lock(&self.state);
            if !state.alive {
                return;
            }
            state.stats.events += 1;
        }
        self.forward(envelope);
    }
}

/// The live link between one DevTools companion's frontend and the page it inspects. Closing or
/// dropping it ends the link for good; a reopened companion gets a new bridge.
pub struct DevToolsBridge {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for DevToolsBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevToolsBridge")
            .field("owner", &self.inner.owner)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl DevToolsBridge {
    /// Links a frontend reached through `to_frontend` to the page whose session is `inspected`,
    /// and starts forwarding the page's events. Feed the frontend's messages to the returned
    /// [`Self::inbound`].
    #[must_use]
    pub fn new(inspected: CdpHandle, to_frontend: FrontendSink) -> Self {
        let owner = inspected.new_raw_owner();
        let inner = Arc::new(Inner {
            inspected,
            owner,
            to_frontend,
            state: Mutex::new(State {
                alive: true,
                ..State::default()
            }),
        });
        let weak = Arc::downgrade(&inner);
        let listener = inner
            .inspected
            .add_raw_event_listener(Arc::new(move |envelope: &Value| {
                if let Some(inner) = weak.upgrade() {
                    inner.event(envelope);
                }
            }));
        lock(&inner.state).listener = Some(listener);
        Self { inner }
    }

    /// The handler for the frontend's messages: each is one CDP request envelope (JSON text).
    #[must_use]
    pub fn inbound(&self) -> Arc<dyn Fn(&str) + Send + Sync> {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        Arc::new(move |message: &str| {
            if let Some(inner) = weak.upgrade() {
                from_frontend(&inner, message);
            }
        })
    }

    /// Hands the frontend one event the host made itself (`Overlay.inspectNodeRequested`).
    /// Returns `false` when the bridge is closed or the frontend could not be reached.
    pub fn deliver_event(&self, envelope: &Value) -> bool {
        {
            let mut state = lock(&self.inner.state);
            if !state.alive {
                return false;
            }
            state.stats.delivered += 1;
        }
        self.inner.forward(envelope)
    }

    /// Whether the page answered the frontend's `method` (on its root session) successfully at
    /// least once.
    #[must_use]
    pub fn succeeded(&self, method: &str) -> bool {
        lock(&self.inner.state).succeeded.contains(method)
    }

    /// Whether the frontend is ready to reveal a node: its DOM and Overlay agents are enabled on
    /// the page's root session.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let state = lock(&self.inner.state);
        state.alive
            && state.succeeded.contains("Overlay.enable")
            && state.succeeded.contains("DOM.enable")
    }

    /// Whether the frontend sent `Emulation.*` overrides since [`Self::clear_emulation`].
    #[must_use]
    pub fn emulation_overridden(&self) -> bool {
        !lock(&self.inner.state).emulation.is_empty()
    }

    /// Forgets the frontend's emulation overrides (the host reset them).
    pub fn clear_emulation(&self) {
        lock(&self.inner.state).emulation.clear();
    }

    /// The bridge's counters.
    #[must_use]
    pub fn stats(&self) -> BridgeStats {
        lock(&self.inner.state).stats
    }

    /// The frontend's most recent requests, oldest first.
    #[must_use]
    pub fn records(&self) -> Vec<BridgeRecord> {
        lock(&self.inner.state).records.iter().cloned().collect()
    }

    /// How many of the frontend's requests still wait for the page.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.inner.inspected.pending_for_owner(self.inner.owner)
    }

    /// Whether the bridge still links the frontend and the page.
    #[must_use]
    pub fn is_open(&self) -> bool {
        lock(&self.inner.state).alive
    }

    /// Ends the link: no more messages either way, and the frontend's pending requests are
    /// discarded unanswered.
    pub fn close(&self) {
        let listener = {
            let mut state = lock(&self.inner.state);
            state.alive = false;
            state.listener.take()
        };
        if let Some(listener) = listener {
            self.inner.inspected.remove_event_listener(listener);
        }
        self.inner.inspected.discard_owner(self.inner.owner);
    }
}

impl Drop for DevToolsBridge {
    fn drop(&mut self) {
        self.close();
    }
}

fn from_frontend(inner: &Arc<Inner>, message: &str) {
    let Ok(envelope) = serde_json::from_str::<Value>(message) else {
        return;
    };
    let method = envelope
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let seq = {
        let mut state = lock(&inner.state);
        if !state.alive {
            return;
        }
        state.stats.requests += 1;
        if method.starts_with("Emulation.") {
            state.emulation.insert(method.clone());
        }
        state.next_seq += 1;
        let seq = state.next_seq;
        if state.records.len() == MAX_RECORDS {
            state.records.pop_front();
        }
        state.records.push_back(BridgeRecord {
            seq,
            method,
            frontend_id: envelope.get("id").cloned().unwrap_or(Value::Null),
            upstream_id: None,
            session: envelope
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            outcome: None,
        });
        seq
    };
    let weak = Arc::downgrade(inner);
    let upstream = inner.inspected.send_raw(
        inner.owner,
        envelope,
        Box::new(move |reply| {
            if let Some(inner) = weak.upgrade() {
                inner.reply(seq, &reply);
            }
        }),
    );
    if let Some(record) = lock(&inner.state).records.iter_mut().find(|r| r.seq == seq) {
        record.upstream_id = upstream;
    }
}

/// The event that makes a ready frontend reveal `backend_node_id` in its Elements panel. It is an
/// event of the page's root session (no `sessionId`), where `DOM.getNodeForLocation` found it.
#[must_use]
pub fn inspect_node_event(backend_node_id: i64) -> Value {
    serde_json::json!({
        "method": "Overlay.inspectNodeRequested",
        "params": { "backendNodeId": backend_node_id },
    })
}

/// Converts a point in view coordinates (logical points) to the document CSS coordinates
/// `DOM.getNodeForLocation` takes, from the page's `Page.getLayoutMetrics`: the visual viewport's
/// page zoom (`zoom`, CSS to view points) and pinch scale (`scale`) shrink the offset, and its
/// scroll position in the document (`pageX`, `pageY`) moves it.
#[must_use]
pub fn document_point(layout_metrics: &Value, x: f32, y: f32) -> (f64, f64) {
    let viewport = &layout_metrics["cssVisualViewport"];
    let positive = |key: &str| {
        viewport[key]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0)
    };
    let finite = |key: &str| {
        viewport[key]
            .as_f64()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
    };
    let factor = positive("zoom") * positive("scale");
    (
        finite("pageX") + f64::from(x) / factor,
        finite("pageY") + f64::from(y) / factor,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::{CdpCore, UiTask};
    use serde_json::json;

    fn run_now(task: UiTask) -> bool {
        task();
        true
    }

    struct Rig {
        core: Arc<Mutex<CdpCore>>,
        handle: CdpHandle,
        sent: Arc<Mutex<Vec<Value>>>,
        frontend: Arc<Mutex<Vec<Value>>>,
        bridge: DevToolsBridge,
    }

    fn rig() -> Rig {
        let core = Arc::new(Mutex::new(CdpCore::default()));
        let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = sent.clone();
        let handle = CdpHandle::new(
            core.clone(),
            run_now,
            Arc::new(move |bytes| {
                sink.lock()
                    .expect("lock")
                    .push(serde_json::from_slice(bytes).expect("json"));
                Ok(())
            }),
        );
        let frontend = Arc::new(Mutex::new(Vec::<Value>::new()));
        let to = frontend.clone();
        let bridge = DevToolsBridge::new(
            handle.clone(),
            Box::new(move |text| {
                to.lock()
                    .expect("lock")
                    .push(serde_json::from_str(&text).expect("json"));
                true
            }),
        );
        Rig {
            core,
            handle,
            sent,
            frontend,
            bridge,
        }
    }

    fn upstream_id(rig: &Rig, method: &str) -> i64 {
        rig.sent
            .lock()
            .expect("lock")
            .iter()
            .find(|m| m["method"] == method)
            .and_then(|m| m["id"].as_i64())
            .expect("sent upstream")
    }

    #[test]
    fn frontend_and_automation_share_the_session_without_cross_talk() {
        let rig = rig();
        let inbound = rig.bridge.inbound();
        let (tx, automation) = std::sync::mpsc::channel();
        // Automation's request takes upstream id 1; the frontend also calls its requests 1, 2.
        rig.handle.send(
            "Runtime.evaluate",
            json!({"expression": "'automation'"}),
            Box::new(move |r| tx.send(r).expect("rx")),
        );
        inbound(r#"{"id":1,"method":"DOM.enable","params":{}}"#);
        inbound(r#"{"id":2,"method":"Overlay.enable","params":{}}"#);
        assert!(!rig.bridge.is_ready());
        let dom = upstream_id(&rig, "DOM.enable");
        let overlay = upstream_id(&rig, "Overlay.enable");
        assert_ne!(dom, 1, "the frontend's id 1 travels under another id");
        {
            let mut core = rig.core.lock().expect("lock");
            core.on_message(format!(r#"{{"id":{overlay},"result":{{}}}}"#).as_bytes());
            core.on_message(br#"{"id":1,"result":{"result":{"value":"automation"}}}"#);
            core.on_message(format!(r#"{{"id":{dom},"result":{{}}}}"#).as_bytes());
            core.on_message(br#"{"method":"DOM.documentUpdated","params":{}}"#);
        }
        assert_eq!(
            automation.try_recv().expect("automation reply"),
            Ok(json!({"result": {"value": "automation"}}))
        );
        assert_eq!(
            *rig.frontend.lock().expect("lock"),
            vec![
                json!({"id": 2, "result": {}}),
                json!({"id": 1, "result": {}}),
                json!({"method": "DOM.documentUpdated", "params": {}}),
            ],
            "the frontend sees its own replies under its own ids, then the event"
        );
        assert!(rig.bridge.is_ready());
        let records = rig.bridge.records();
        assert_eq!(records[0].frontend_id, json!(1));
        assert_eq!(
            records[0].upstream_id,
            Some(i32::try_from(dom).expect("id"))
        );
        assert_eq!(records[0].outcome, Some(BridgeOutcome::Ok));
        assert_eq!(
            rig.bridge.stats(),
            BridgeStats {
                requests: 2,
                replies: 2,
                events: 1,
                delivered: 0,
                undelivered: 0,
            }
        );
    }

    #[test]
    fn a_closed_bridge_drops_late_replies_and_events() {
        let rig = rig();
        let inbound = rig.bridge.inbound();
        inbound(r#"{"id":5,"method":"Emulation.setDeviceMetricsOverride","params":{}}"#);
        assert!(rig.bridge.emulation_overridden());
        let upstream = upstream_id(&rig, "Emulation.setDeviceMetricsOverride");
        assert_eq!(rig.bridge.pending(), 1);
        rig.bridge.close();
        assert_eq!(rig.bridge.pending(), 0, "pending mappings are discarded");
        {
            let mut core = rig.core.lock().expect("lock");
            core.on_message(format!(r#"{{"id":{upstream},"result":{{}}}}"#).as_bytes());
            core.on_message(br#"{"method":"DOM.documentUpdated","params":{}}"#);
        }
        inbound(r#"{"id":6,"method":"DOM.enable"}"#);
        assert!(!rig.bridge.deliver_event(&inspect_node_event(3)));
        assert!(
            rig.frontend.lock().expect("lock").is_empty(),
            "nothing reaches a closed frontend"
        );
        assert_eq!(
            rig.sent.lock().expect("lock").len(),
            1,
            "nothing more is sent"
        );
        assert!(
            rig.bridge.emulation_overridden(),
            "the override is still remembered"
        );
        rig.bridge.clear_emulation();
        assert!(!rig.bridge.emulation_overridden());
    }

    #[test]
    fn errors_and_sessions_reach_the_frontend_whole() {
        let rig = rig();
        let inbound = rig.bridge.inbound();
        inbound(r#"{"id":9,"sessionId":"S","method":"Runtime.evaluate","params":{}}"#);
        let upstream = upstream_id(&rig, "Runtime.evaluate");
        rig.core.lock().expect("lock").on_message(
            format!(
                r#"{{"id":{upstream},"sessionId":"S","error":{{"code":-32601,"message":"nope"}}}}"#
            )
            .as_bytes(),
        );
        assert_eq!(
            *rig.frontend.lock().expect("lock"),
            vec![json!({"id": 9, "sessionId": "S",
                "error": {"code": -32601, "message": "nope"}})]
        );
        assert_eq!(
            rig.bridge.records()[0].outcome,
            Some(BridgeOutcome::Error {
                code: -32601,
                message: "nope".into()
            })
        );
        assert!(rig.bridge.deliver_event(&inspect_node_event(42)));
        assert_eq!(
            rig.frontend.lock().expect("lock")[1],
            json!({"method": "Overlay.inspectNodeRequested", "params": {"backendNodeId": 42}})
        );
    }

    #[test]
    fn view_points_become_document_css_points() {
        let plain = json!({"cssVisualViewport": {"pageX": 0, "pageY": 0, "zoom": 1, "scale": 1}});
        assert_eq!(document_point(&plain, 10.0, 20.0), (10.0, 20.0));
        let scrolled =
            json!({"cssVisualViewport": {"pageX": 15, "pageY": 800, "zoom": 1, "scale": 1}});
        assert_eq!(document_point(&scrolled, 10.0, 20.0), (25.0, 820.0));
        let zoomed =
            json!({"cssVisualViewport": {"pageX": 0, "pageY": 400, "zoom": 2, "scale": 1.25}});
        assert_eq!(document_point(&zoomed, 50.0, 100.0), (20.0, 440.0));
        assert_eq!(
            document_point(&json!({}), 3.0, 4.0),
            (3.0, 4.0),
            "missing metrics fall back to identity"
        );
        assert_eq!(
            document_point(
                &json!({"cssVisualViewport": {"zoom": 0, "pageY": "x"}}),
                3.0,
                4.0
            ),
            (3.0, 4.0),
            "nonsense metrics fall back to identity"
        );
    }
}
