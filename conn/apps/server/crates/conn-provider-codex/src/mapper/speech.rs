//! What was said in a voice call outside every turn, as Codex's canonical timeline has it:
//! `thread/realtime/item/completed` with a `transcriptSegment`.
//!
//! Nothing else of a call becomes history. The deltas and `transcript/done` repeat a segment, and
//! `sessionInputSaved` is Codex's own note, wrapped in instructions, that carries the same words
//! into the thread's next turn.

use conn_provider_support::redact::redact;

use super::{DRIVER, Env, Mapper, Out, Value, extend, ids, json, ms_time, push_event, ref_strong};

impl<E: Env> Mapper<E> {
    /// Emits the segment on its thread. A repeat gives the same ids, which are stored once.
    pub(super) fn speech(&mut self, p: &Value, out: &mut Vec<Out>) {
        let item = &p["item"];
        let role = item["role"].as_str();
        let user = role == Some("user");
        if item["type"] != "transcriptSegment" || !(user || role == Some("assistant")) {
            return;
        }
        let (Some(native), Some(session), Some(id)) = (
            p["threadId"].as_str(),
            item["realtimeSessionId"].as_str(),
            item["id"].as_str(),
        ) else {
            return;
        };
        let text = redact(item["text"].as_str().unwrap_or_default());
        let Some(thread) = self.root_thread(native).filter(|_| !text.is_empty()) else {
            return;
        };
        let (thread_id, provider_thread_id) = (thread["appThreadId"].clone(), thread["id"].clone());
        let at = ms_time(&mut self.env, &item["observedAtMs"]);
        let message_id = ids::speech("message", DRIVER, native, session, id);
        let author = json!({
            "createdBy": if user { "user" } else { "agent" }, "creationSource": "provider",
        });
        let mut message = json!({
            "id": message_id, "threadId": thread_id, "runId": null, "nodeId": null,
            "role": role, "text": text, "attachments": [], "streaming": false,
            "createdAt": at, "updatedAt": at,
        });
        extend(&mut message, author.clone());
        let mut turn_item = json!({
            "id": ids::speech("turn-item", DRIVER, native, session, id),
            "threadId": thread_id, "runId": null, "nodeId": null,
            "providerThreadId": provider_thread_id, "providerTurnId": null,
            "nativeItemRef": ref_strong(id), "parentItemId": null, "ordinal": 0,
            "status": "completed", "title": null,
            "startedAt": at, "completedAt": at, "updatedAt": at,
            "messageId": message_id, "text": text,
        });
        if user {
            extend(&mut turn_item, author);
            extend(
                &mut turn_item,
                json!({"type": "user_message", "inputIntent": "turn_start", "attachments": []}),
            );
        } else {
            extend(
                &mut turn_item,
                json!({"type": "assistant_message", "streaming": false}),
            );
        }
        push_event(
            out,
            json!({"type": "speech", "message": message, "turnItem": turn_item}),
        );
    }
}
