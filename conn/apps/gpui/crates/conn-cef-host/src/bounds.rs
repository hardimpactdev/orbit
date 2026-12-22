//! Keeps page-made payloads inside one IPC message ([`MAX_MESSAGE_BYTES`]) before they are
//! encoded, so a page can never make the host drop its client (`send_or_evict` evicts a client
//! whose message cannot be sent, closing every page it holds).
//!
//! - **Replies** whose encoding would not fit keep their correlation and turn into a failure: a
//!   `JsResult` into [`JsOutcome::Exception`] ([`JS_TOO_LARGE`]), a `CdpResult` into
//!   [`CdpOutcome::Error`] `-32000` ([`CDP_TOO_LARGE`]).
//! - **CDP events** whose encoding would not fit keep their method and get bounded `params`: a
//!   JSON object `{"_truncated": true, "reason": ...}` ([`cdp_event_placeholder`]).
//! - **Console and dialog text** longer than [`MAX_TEXT_BYTES`] is cut on a UTF-8 boundary and
//!   ends in [`TRUNCATION_MARKER`]. Even with every byte escaped, a prompt's two fields stay well
//!   inside the limit, so a dialog always reaches its controller and never waits unanswerable.
//!
//! Every other message passes untouched: state the registry already changed (an `Attached`, say)
//! is never dropped or altered here, and a message that still cannot be sent is the transport's
//! failure, as before.

use conn_web_proto::{CdpOutcome, DialogKind, HostToClient, JsOutcome, MAX_MESSAGE_BYTES};
use serde_json::{Value, json};
use std::io;

/// The longest console or dialog text forwarded, in bytes, marker included.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// What ends a cut console or dialog text.
pub const TRUNCATION_MARKER: &str = "\u{2026} [truncated: exceeded IPC size limit]";
/// The exception a too-large `JsResult` turns into.
pub const JS_TOO_LARGE: &str = "JavaScript result exceeded IPC size limit";
/// The error a too-large `CdpResult` turns into (code `-32000`).
pub const CDP_TOO_LARGE: &str = "CDP result exceeded IPC size limit";
/// Why a CDP event's `params` were replaced.
pub const CDP_EVENT_TOO_LARGE: &str = "CDP event params exceeded IPC size limit";
/// The CDP server error code a too-large `CdpResult` carries.
pub const CDP_SERVER_ERROR: i64 = -32000;

/// `message`, bounded to fit one IPC message (see the module docs).
#[must_use]
pub fn bound(mut message: HostToClient) -> HostToClient {
    let oversized = matches!(
        message,
        HostToClient::JsResult { .. }
            | HostToClient::CdpResult { .. }
            | HostToClient::CdpEvent { .. }
    ) && !fits(&message);
    match &mut message {
        HostToClient::JsResult { outcome, .. } if oversized => {
            *outcome = JsOutcome::Exception {
                message: JS_TOO_LARGE.into(),
            };
        }
        HostToClient::CdpResult { outcome, .. } if oversized => {
            *outcome = CdpOutcome::Error {
                code: CDP_SERVER_ERROR,
                message: CDP_TOO_LARGE.into(),
            };
        }
        HostToClient::CdpEvent { params, .. } if oversized => *params = cdp_event_placeholder(),
        HostToClient::Console {
            message: Some(text),
            ..
        } => truncate_text(text),
        HostToClient::Dialog(request) => match &mut request.kind {
            DialogKind::Alert { message } | DialogKind::Confirm { message } => {
                truncate_text(message);
            }
            DialogKind::Prompt {
                message,
                default_text,
            } => {
                truncate_text(message);
                truncate_text(default_text);
            }
            DialogKind::BeforeUnload { .. } => {}
        },
        _ => {}
    }
    message
}

/// The `params` an oversized CDP event carries instead of its own.
#[must_use]
pub fn cdp_event_placeholder() -> Value {
    json!({ "_truncated": true, "reason": CDP_EVENT_TOO_LARGE })
}

/// Whether `message` encodes within [`MAX_MESSAGE_BYTES`]; stops counting once it does not.
fn fits(message: &HostToClient) -> bool {
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            if self.0 > MAX_MESSAGE_BYTES {
                return Err(io::Error::other("too large"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Counter(0), message).is_ok()
}

/// Cuts `text` past [`MAX_TEXT_BYTES`] on a character boundary and appends the marker.
fn truncate_text(text: &mut String) {
    if text.len() <= MAX_TEXT_BYTES {
        return;
    }
    let mut cut = MAX_TEXT_BYTES - TRUNCATION_MARKER.len();
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str(TRUNCATION_MARKER);
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_web_proto::{
        ConsoleLevel, DialogId, DialogRequest, DocumentId, PageId, RequestId, decode, encode,
    };

    const OVER: usize = MAX_MESSAGE_BYTES + 1024;

    fn round_trip(message: &HostToClient) -> HostToClient {
        decode(&encode(message).expect("fits")).expect("decodes")
    }

    #[test]
    fn an_oversized_js_result_keeps_its_request_and_becomes_an_exception() {
        let big = HostToClient::JsResult {
            request: RequestId(7),
            outcome: JsOutcome::Value {
                json: format!("\"{}\"", "x".repeat(OVER)),
            },
        };
        assert_eq!(
            round_trip(&bound(big)),
            HostToClient::JsResult {
                request: RequestId(7),
                outcome: JsOutcome::Exception {
                    message: JS_TOO_LARGE.into()
                },
            }
        );
        let small = HostToClient::JsResult {
            request: RequestId(8),
            outcome: JsOutcome::Value { json: "1".into() },
        };
        assert_eq!(bound(small.clone()), small, "a small result is untouched");
    }

    #[test]
    fn an_oversized_cdp_result_keeps_its_request_and_becomes_a_server_error() {
        let big = HostToClient::CdpResult {
            request: RequestId(3),
            page: PageId(2),
            outcome: CdpOutcome::Ok {
                result: json!({ "data": "y".repeat(OVER) }),
            },
        };
        assert_eq!(
            round_trip(&bound(big)),
            HostToClient::CdpResult {
                request: RequestId(3),
                page: PageId(2),
                outcome: CdpOutcome::Error {
                    code: -32000,
                    message: CDP_TOO_LARGE.into()
                },
            }
        );
    }

    #[test]
    fn oversized_cdp_event_params_become_a_bounded_marker_object() {
        let array: Vec<Value> = (0..OVER / 8).map(|i| json!(i * 1_000_003)).collect();
        let mut object = serde_json::Map::new();
        for i in 0..OVER / 16 {
            object.insert(format!("key-{i:08}"), json!("value-value"));
        }
        for params in [Value::Array(array), Value::Object(object)] {
            let event = HostToClient::CdpEvent {
                page: PageId(1),
                method: "Network.dataReceived".into(),
                params,
            };
            assert!(!fits(&event), "the fixture is oversized");
            let HostToClient::CdpEvent {
                page,
                method,
                params,
            } = round_trip(&bound(event))
            else {
                panic!("still a CDP event");
            };
            assert_eq!((page, method.as_str()), (PageId(1), "Network.dataReceived"));
            assert_eq!(params, cdp_event_placeholder());
            assert_eq!(params["_truncated"], json!(true));
        }
        let small = HostToClient::CdpEvent {
            page: PageId(1),
            method: "Page.loadEventFired".into(),
            params: json!({ "timestamp": 1.5 }),
        };
        assert_eq!(bound(small.clone()), small);
    }

    #[test]
    fn console_and_dialog_text_is_cut_on_a_character_boundary() {
        // Two-byte characters: an odd limit would split one.
        let long = "\u{e9}".repeat(OVER);
        let HostToClient::Console {
            message: Some(text),
            ..
        } = round_trip(&bound(HostToClient::Console {
            page: PageId(1),
            document: DocumentId(1),
            level: ConsoleLevel::Info,
            message: Some(long),
        }))
        else {
            panic!("console text");
        };
        assert!(text.len() <= MAX_TEXT_BYTES && text.ends_with(TRUNCATION_MARKER));
        assert!(
            text.trim_end_matches(TRUNCATION_MARKER)
                .chars()
                .all(|c| c == '\u{e9}')
        );

        // Control characters escape to six bytes each, in both prompt fields, and still fit.
        let worst = "\u{1}".repeat(OVER);
        let prompt = HostToClient::Dialog(DialogRequest {
            id: DialogId(1),
            page: PageId(1),
            document: DocumentId(1),
            origin: "https://a.test".into(),
            kind: DialogKind::Prompt {
                message: worst.clone(),
                default_text: worst,
            },
        });
        let HostToClient::Dialog(request) = round_trip(&bound(prompt)) else {
            panic!("dialog");
        };
        let DialogKind::Prompt {
            message,
            default_text,
        } = request.kind
        else {
            panic!("prompt");
        };
        for text in [message, default_text] {
            assert!(text.len() <= MAX_TEXT_BYTES && text.ends_with(TRUNCATION_MARKER));
        }
        let short = HostToClient::Dialog(DialogRequest {
            id: DialogId(2),
            page: PageId(1),
            document: DocumentId(1),
            origin: "https://a.test".into(),
            kind: DialogKind::Alert {
                message: "hi".into(),
            },
        });
        assert_eq!(bound(short.clone()), short);
    }
}
