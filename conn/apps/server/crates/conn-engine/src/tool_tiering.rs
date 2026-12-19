//! Type-agnostic tool-output tiering and safe inline projection (`M2.5` / `M2.6`).
//!
//! Empirically grounded on production `agent` measurements (572 threads / 224k `turnItems`):
//! - 83.5% of tool items are `< 8 KiB`; the top 16.5% (`>= 8 KiB`) hold **83.2%** of all bytes.
//! - 98.9% of `>= 128 KiB` items (`1,062 MiB` / `1,074 MiB`) are `dynamic_tool` items with JSON
//!   object/array `output` or `input` fields, which string-only truncation completely misses.
//!
//! This module splits any oversized field (`output`, `input`, `diffStr`, `changes`) regardless of
//! JSON type into:
//! 1. A bounded, valid inline preview (`2 KiB` UTF-8 head+tail for strings; compact structured
//!    summary preserving card metadata for JSON objects/arrays — never broken JSON), and
//! 2. An extracted [`ColdFieldPayload`] written once to [`crate::ColdPackStore`] and hydrated
//!    lazily via `orchestration.getTurnItem`.

use conn_contract::tool_output::{
    compact_dynamic_tool_output, html_render_from_tool_item, mcp_app_from_tool_item,
    preview_recording_id_from_tool_item,
};
use serde_json::{Map, Value, json};

/// Inline threshold above which a tool field is offloaded to [`crate::ColdPackStore`].
pub const INLINE_TOOL_THRESHOLD_BYTES: usize = 8 * 1024;

/// Maximum UTF-8 byte length of an inline head+tail preview kept inside SQLite / wire turns.
pub const INLINE_PREVIEW_BYTES: usize = 2 * 1024;

/// Safety cap for a single cold-stored field (4 MiB raw JSON) so runaway dumps cannot fill packs.
pub const MAX_COLD_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Higher inline cap for MCP app / HTML embedded-document / preview-recording cards that need
/// structured output fields to remount without cold expiry breaking historical cards.
pub const EMBEDDED_CARD_INLINE_CAP_BYTES: usize = 256 * 1024;

/// A single extracted field ready to be stored in [`crate::ColdPackStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColdFieldPayload {
    /// JSON field name on the turn item (`"output"`, `"input"`, `"diffStr"`, or `"changes"`).
    pub field: String,
    /// Exact UTF-8 JSON bytes of the original value (bounded by [`MAX_COLD_OUTPUT_BYTES`]).
    pub raw_json_bytes: Vec<u8>,
    /// Original serialized byte length before any safety ceiling was applied.
    pub original_bytes: u64,
}

/// Truncates UTF-8 `text` to at most `max_bytes`, keeping head and tail on valid char boundaries.
#[must_use]
pub fn truncate_head_tail(text: &str, max_bytes: usize) -> Option<String> {
    if text.len() <= max_bytes {
        return None;
    }
    let omitted = text.len().saturating_sub(max_bytes);
    let marker = format!("\n\n...[truncated {omitted} bytes]...\n\n");
    if max_bytes <= marker.len() {
        return Some(marker);
    }
    let budget = max_bytes - marker.len();
    let head_budget = budget / 2;
    let tail_budget = budget - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(tail_budget);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = text.get(..head_end).unwrap_or_default();
    let tail = text.get(tail_start..).unwrap_or_default();
    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(&marker);
    out.push_str(tail);
    Some(out)
}

/// Returns whether a `dynamic_tool` item carries an embedded HTML document, MCP app, preview
/// recording, or Orbit task card whose structured output must remain inline up to
/// [`EMBEDDED_CARD_INLINE_CAP_BYTES`].
#[must_use]
fn is_card_protected_tool(payload: &Value) -> bool {
    if html_render_from_tool_item(payload).is_some()
        || mcp_app_from_tool_item(payload).is_some()
        || preview_recording_id_from_tool_item(payload).is_some()
    {
        return true;
    }
    payload
        .get("toolName")
        .and_then(Value::as_str)
        .is_some_and(|name| {
            name.contains("render_html")
                || name.contains("mcp_app")
                || (name.contains("orbit") && name.contains("task"))
                // A brief proposal stays whole for its card (`MAX_BRIEF_PROPOSAL_BYTES`, under the card cap).
                || name.ends_with(conn_contract::brief_proposal::BRIEF_PROPOSAL_TOOL)
        })
}

/// Builds a compact, valid JSON preview for an oversized structured JSON `output` or `input`
/// value so downstream card mappers and renderers never encounter truncated/invalid JSON.
fn compact_structured_preview(value: &Value, original_bytes: usize) -> Value {
    let mut summary = Map::new();
    summary.insert("_connTiered".to_owned(), Value::Bool(true));
    summary.insert("omitted".to_owned(), Value::Bool(true));
    summary.insert(
        "originalBytes".to_owned(),
        Value::Number((original_bytes as u64).into()),
    );

    // Preserve small scalar metadata fields (status, title, id, ok, error, summary, etc.) so
    // timelines and cards retain rich context without keeping megabytes of raw bodies.
    if let Some(compact) = compact_dynamic_tool_output(value) {
        for (k, v) in compact {
            let serialized_len = serde_json::to_vec(&v).map_or(usize::MAX, |b| b.len());
            if serialized_len <= 512 && !summary.contains_key(&k) {
                summary.insert(k, v);
            }
        }
    } else if let Some(obj) = value.as_object() {
        for key in [
            "status", "ok", "error", "title", "summary", "id", "taskId", "exitCode", "path",
        ] {
            if let Some(v) = obj.get(key) {
                let serialized_len = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
                if serialized_len <= 512 && !summary.contains_key(key) {
                    summary.insert(key.to_owned(), v.clone());
                }
            }
        }
        summary.insert(
            "keyCount".to_owned(),
            Value::Number((obj.len() as u64).into()),
        );
    } else if let Some(arr) = value.as_array() {
        summary.insert(
            "itemCount".to_owned(),
            Value::Number((arr.len() as u64).into()),
        );
    }

    let rendered = serde_json::to_string(value).unwrap_or_default();
    let preview = truncate_head_tail(&rendered, INLINE_PREVIEW_BYTES).unwrap_or(rendered);
    summary.insert("preview".to_owned(), Value::String(preview));
    Value::Object(summary)
}

/// Builds compact per-file summaries for an oversized `file_change.changes` array.
fn compact_file_changes_preview(changes: &[Value]) -> Value {
    let items: Vec<Value> = changes
        .iter()
        .take(64)
        .map(|entry| {
            let mut m = Map::new();
            for key in [
                "path",
                "filePath",
                "fileName",
                "kind",
                "status",
                "linesAdded",
                "linesRemoved",
                "additions",
                "deletions",
            ] {
                if let Some(v) = entry.get(key) {
                    m.insert(key.to_owned(), v.clone());
                }
            }
            m.insert("diffOmitted".to_owned(), Value::Bool(true));
            Value::Object(m)
        })
        .collect();
    Value::Array(items)
}

/// Applies the safety ceiling (`MAX_COLD_OUTPUT_BYTES`) to a serialized JSON value before storing
/// it in [`crate::ColdPackStore`].
fn bound_cold_json(value: &Value, raw_bytes: Vec<u8>) -> Vec<u8> {
    if raw_bytes.len() <= MAX_COLD_OUTPUT_BYTES {
        return raw_bytes;
    }
    match value {
        Value::String(s) => {
            let capped = truncate_head_tail(s, MAX_COLD_OUTPUT_BYTES.saturating_sub(64))
                .unwrap_or_else(|| s.clone());
            serde_json::to_vec(&Value::String(capped)).unwrap_or(raw_bytes)
        }
        _ => {
            let rendered = String::from_utf8_lossy(&raw_bytes);
            let capped = truncate_head_tail(&rendered, MAX_COLD_OUTPUT_BYTES.saturating_sub(256))
                .unwrap_or_else(|| rendered.into_owned());
            serde_json::to_vec(&json!({
                "_connColdCapped": true,
                "originalBytes": raw_bytes.len(),
                "preview": capped,
            }))
            .unwrap_or_default()
        }
    }
}

/// Splits any oversized fields on a turn-item JSON payload (`command_execution`, `dynamic_tool`,
/// `file_change`) at `inline_threshold` bytes, replacing them in-place with compact, valid inline
/// previews and returning extracted [`ColdFieldPayload`] values for [`crate::ColdPackStore`].
pub fn tier_turn_item_payload_with_threshold(
    payload: &mut Value,
    inline_threshold: usize,
) -> Vec<ColdFieldPayload> {
    let Some(item_type) = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Vec::new();
    };
    let card_protected = item_type == "dynamic_tool" && is_card_protected_tool(payload);
    let output_threshold = if card_protected {
        EMBEDDED_CARD_INLINE_CAP_BYTES.max(inline_threshold)
    } else {
        inline_threshold
    };

    let fields: &[(&str, usize)] = match item_type.as_str() {
        "command_execution" => &[("output", inline_threshold)],
        "dynamic_tool" => &[("output", output_threshold), ("input", inline_threshold)],
        "file_change" => &[("diffStr", inline_threshold), ("changes", inline_threshold)],
        _ => return Vec::new(),
    };

    let mut extracted = Vec::new();
    let mut output_omitted = false;
    let mut original_output_bytes: Option<u64> = None;

    for &(field, threshold) in fields {
        let Some(current) = payload.get(field) else {
            continue;
        };
        if current.is_null() {
            continue;
        }
        // Skip values that were already tiered into a preview object.
        if current
            .as_object()
            .and_then(|m| m.get("_connTiered"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            continue;
        }
        let Ok(raw_bytes) = serde_json::to_vec(current) else {
            continue;
        };
        if raw_bytes.len() <= threshold {
            continue;
        }
        let original_len = raw_bytes.len();
        let replacement = match (field, current) {
            (_, Value::String(text)) => {
                let preview =
                    truncate_head_tail(text, INLINE_PREVIEW_BYTES).unwrap_or_else(|| text.clone());
                Value::String(preview)
            }
            ("changes", Value::Array(arr)) => compact_file_changes_preview(arr),
            _ => compact_structured_preview(current, original_len),
        };
        let cold_bytes = bound_cold_json(current, raw_bytes);
        extracted.push(ColdFieldPayload {
            field: field.to_owned(),
            raw_json_bytes: cold_bytes,
            original_bytes: original_len as u64,
        });
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(field.to_owned(), replacement);
        }
        if matches!(field, "output" | "diffStr" | "changes") {
            output_omitted = true;
            original_output_bytes = Some(
                original_output_bytes
                    .unwrap_or(0)
                    .saturating_add(original_len as u64),
            );
        }
    }

    if output_omitted && let Some(obj) = payload.as_object_mut() {
        obj.insert("outputOmitted".to_owned(), Value::Bool(true));
        if let Some(bytes) = original_output_bytes {
            obj.insert(
                "originalOutputBytes".to_owned(),
                Value::Number(bytes.into()),
            );
        }
    }
    extracted
}

/// Convenience wrapper using [`INLINE_TOOL_THRESHOLD_BYTES`] (`8 KiB`).
pub fn tier_turn_item_payload(payload: &mut Value) -> Vec<ColdFieldPayload> {
    tier_turn_item_payload_with_threshold(payload, INLINE_TOOL_THRESHOLD_BYTES)
}

/// Restores one hydrated field from [`crate::ColdPackStore`] back onto a turn-item JSON object
/// (used by `orchestration.getTurnItem`). Returns `true` if the JSON value parsed and was applied.
pub fn hydrate_turn_item_field(payload: &mut Value, field: &str, raw_json_bytes: &[u8]) -> bool {
    let Ok(restored) = serde_json::from_slice::<Value>(raw_json_bytes) else {
        return false;
    };
    let Some(obj) = payload.as_object_mut() else {
        return false;
    };
    obj.insert(field.to_owned(), restored);
    if matches!(field, "output" | "diffStr" | "changes") {
        obj.insert("outputOmitted".to_owned(), Value::Bool(false));
        obj.remove("outputExpired");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_large_dynamic_tool_json_object_and_hydrates_losslessly() {
        let big_rows: Vec<Value> = (0..400)
            .map(|i| json!({"id": i, "line": format!("src/module_{i}.rs: matching output line")}))
            .collect();
        let original_output = json!({"status": "ok", "results": big_rows});
        let mut item = json!({
            "id": "ti-1",
            "type": "dynamic_tool",
            "toolName": "grep_search",
            "output": original_output,
        });

        let extracted = tier_turn_item_payload(&mut item);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted[0].field, "output");
        assert_eq!(item["outputOmitted"], Value::Bool(true));
        assert_eq!(item["output"]["_connTiered"], Value::Bool(true));
        assert_eq!(item["output"]["status"], Value::String("ok".to_owned()));
        assert!(
            serde_json::to_vec(&item).expect("serialize").len() < INLINE_TOOL_THRESHOLD_BYTES,
            "inline preview must stay well below 8 KiB"
        );

        assert!(hydrate_turn_item_field(
            &mut item,
            "output",
            &extracted[0].raw_json_bytes
        ));
        assert_eq!(item["output"], original_output);
        assert_eq!(item["outputOmitted"], Value::Bool(false));
    }

    #[test]
    fn preserves_embedded_html_cards_up_to_card_cap() {
        let html = format!("<div>{}</div>", "a".repeat(24 * 1024));
        let mut item = json!({
            "id": "ti-html",
            "type": "dynamic_tool",
            "toolName": "conn_render_html",
            "output": {
                "html": html,
                "title": "Dashboard"
            }
        });
        let extracted = tier_turn_item_payload(&mut item);
        assert!(
            extracted.is_empty(),
            "24 KiB HTML card under 256 KiB cap must stay inline"
        );
    }

    #[test]
    fn keeps_brief_proposals_inline_up_to_card_cap() {
        let proposal =
            json!({"orbitTaskBriefProposal": {"title": "t", "problem": ["p".repeat(30 * 1024)]}});
        let mut item = json!({
            "id": "ti-proposal",
            "type": "dynamic_tool",
            "toolName": "mcp__conn__propose_orbit_task_brief",
            "output": {"content": [{"type": "text", "text": proposal.to_string()}], "structuredContent": proposal},
        });
        assert!(tier_turn_item_payload(&mut item).is_empty());
        assert!(item.get("outputOmitted").is_none());
    }

    #[test]
    fn leaves_small_items_under_8kib_untouched() {
        let mut item = json!({
            "id": "ti-small",
            "type": "command_execution",
            "output": "ok\n".repeat(100),
        });
        let extracted = tier_turn_item_payload(&mut item);
        assert!(extracted.is_empty());
        assert!(item.get("outputOmitted").is_none());
    }
}
