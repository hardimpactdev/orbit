//! What was said in a voice call: Codex's canonical `transcriptSegment` items become messages
//! of the thread, outside any run. A segment is its thread, its realtime session and its item
//! id, so the same words said twice stay two messages and a repeated frame changes nothing.
//! A credential that is said is replaced here, before any row holds it.

use std::collections::VecDeque;

use conn_provider::realtime::speech_id;
use conn_provider_support::redact::conversation;
use serde_json::{Value, json};

use super::{DRIVER, Env, Mapper, Out, extend, ids, ms_time, push_event, ref_strong};

/// How many of the latest segments are remembered. The row ids hold beyond that.
const HEARD_KEPT: usize = 256;

/// The native thread of the session's latest call. It stays after the call ends, for a
/// segment that comes late.
pub(super) struct Speech {
    native: String,
    app_thread: String,
    /// `(realtimeSessionId, item id)`, newest last.
    heard: VecDeque<(String, String)>,
}

impl Speech {
    #[cfg(test)]
    pub(super) fn heard(&self) -> usize {
        self.heard.len()
    }
}

impl<E: Env> Mapper<E> {
    /// A voice call starts on the native thread of the app thread `app_thread`.
    pub fn begin_call(&mut self, native: &str, app_thread: &str) {
        if self
            .speech
            .as_ref()
            .is_none_or(|s| s.native != native || s.app_thread != app_thread)
        {
            self.speech = Some(Speech {
                native: native.to_owned(),
                app_thread: app_thread.to_owned(),
                heard: VecDeque::new(),
            });
        }
    }

    /// `thread/realtime/item/completed`. Only a `transcriptSegment` is something that was said:
    /// `turnInputAccepted` and `sessionInputSaved` hold text that Codex wrapped for the model.
    pub(super) fn said(&mut self, p: &Value, out: &mut Vec<Out>) {
        let item = &p["item"];
        if item["type"] != "transcriptSegment" {
            return;
        }
        let user = match item["role"].as_str() {
            Some("user") => true,
            Some("assistant") => false,
            _ => return,
        };
        let (Some(session), Some(id), Some(text)) = (
            item["realtimeSessionId"].as_str(),
            item["id"].as_str(),
            item["text"]
                .as_str()
                .map(conversation)
                .filter(|text| !text.is_empty()),
        ) else {
            return;
        };
        let Some(speech) = self
            .speech
            .as_mut()
            .filter(|speech| p["threadId"] == speech.native.as_str())
        else {
            out.push(Out::Skipped("speech on a thread without a call".into()));
            return;
        };
        if speech.heard.iter().any(|(s, i)| s == session && i == id) {
            return;
        }
        if speech.heard.len() == HEARD_KEPT {
            speech.heard.pop_front();
        }
        speech.heard.push_back((session.to_owned(), id.to_owned()));

        let at = ms_time(&mut self.env, &item["observedAtMs"]);
        let row = |kind| speech_id(kind, DRIVER, &speech.native, session, id);
        let message_id = row("message");
        let (role, kind) = if user {
            ("user", "user_message")
        } else {
            ("assistant", "assistant_message")
        };
        let message = json!({
            "createdBy": if user { "user" } else { "agent" }, "creationSource": "provider",
            "id": message_id, "threadId": speech.app_thread, "runId": null, "nodeId": null,
            "role": role, "text": text, "attachments": [], "streaming": false,
            "createdAt": at, "updatedAt": at,
        });
        let mut turn_item = json!({
            "id": row("turn-item"), "threadId": speech.app_thread, "runId": null, "nodeId": null,
            "providerThreadId": ids::provider_thread_id(DRIVER, &speech.native),
            "providerTurnId": null, "nativeItemRef": ref_strong(id), "parentItemId": null,
            // The engine puts it after everything the thread has.
            "ordinal": 0, "status": "completed", "title": null,
            "startedAt": at, "completedAt": at, "updatedAt": at,
            "type": kind, "messageId": message_id, "text": text,
        });
        extend(
            &mut turn_item,
            if user {
                json!({"createdBy": "user", "creationSource": "provider",
                       "inputIntent": "turn_start", "attachments": []})
            } else {
                json!({"streaming": false})
            },
        );
        push_event(out, json!({"type": "message.updated", "message": message}));
        push_event(
            out,
            json!({"type": "turn_item.updated", "turnItem": turn_item}),
        );
    }
}
