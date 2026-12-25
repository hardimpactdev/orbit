//! Shared Conn tool-name resolution and bounded result metadata (`packages/shared/src/toolOutput.ts`).
use serde_json::{Map, Value, json};
use std::borrow::Cow;

use crate::brief_proposal::{
    MAX_BRIEF_PROPOSAL_BYTES, ORBIT_TASK_BRIEF_PROPOSAL_KEY, OrbitTaskBriefProposal,
};

include!("tool-output-constants.rs");
// packages/shared/src/toolOutput.ts:25-31 (private constants).
const MAX_PARSED_BYTES: usize = 16_384;
const MAX_METADATA_BYTES: usize = 8_192;
const MAX_ID_LENGTH: usize = 256;
const MAX_THREADS: usize = 100;
const MAX_CONTENT_BLOCKS: usize = 32;
const MAX_ENVELOPE_DEPTH: usize = 4;
const MAX_ENVELOPE_NODES: usize = 128;
// packages/shared/src/mcpApp.ts:16-19 (private constants).
const MAX_DOMAINS: usize = 32;
const MAX_RESOURCE_URI_LENGTH: usize = 4096;
/// The JSON text a result may hold while its `orbitTaskBriefProposal` is read: four times the proposal's own ceiling,
/// room for the result's envelope and for the escaping of a result quoted as text inside another (Antigravity's
/// stdout). Only a result over this budget, or a proposal over [`MAX_BRIEF_PROPOSAL_BYTES`], loses its proposal, and
/// then it loses it whole: a proposal is kept entire or not at all, never cut.
const MAX_PROPOSAL_PARSED_BYTES: usize = 4 * MAX_BRIEF_PROPOSAL_BYTES;

pub fn resolve_conn_mcp_tool_id(name: &str) -> Option<&str> {
    let name = js_trim(name);
    let name = name
        .rsplit_once(js_whitespace)
        .filter(|(_, suffix)| {
            suffix.eq_ignore_ascii_case("complete") || suffix.eq_ignore_ascii_case("completed")
        })
        .map_or(name, |(head, _)| head.trim_end_matches(js_whitespace));
    // A known tool by its current name; threads recorded before the rename call the conn_ tools t3_.
    let current = |tool: &str| -> Option<&'static str> {
        let tool = tool
            .strip_prefix("t3_")
            .map_or_else(|| tool.to_owned(), |rest| format!("conn_{rest}"));
        TOOL_NAMES.iter().copied().find(|known| *known == tool)
    };
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = name.get(5..).filter(|_| lower.starts_with("mcp__"))
        && let Some((server, tool)) = rest.split_once("__")
    {
        return ["conn", "conn-direct", "conn_direct"]
            .contains(&server.to_ascii_lowercase().as_str())
            .then(|| current(tool))
            .flatten();
    }
    for prefix in ["conn-direct", "conn_direct", "conn"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let suffix = name.get(name.len() - rest.len()..).unwrap_or_default();
            let tool = suffix.strip_prefix(['.', ':', '/']).or_else(|| {
                suffix
                    .split_once('·')
                    .filter(|(before, _)| js_trim(before).is_empty())
                    .map(|(_, after)| after.trim_start_matches(js_whitespace))
            });
            if let Some(tool) = tool {
                return current(tool);
            }
        }
    }
    let rest = lower
        .strip_prefix("mcp")
        .and_then(|s| {
            let count = s
                .bytes()
                .take(2)
                .take_while(|c| matches!(c, b'-' | b'_'))
                .count();
            (count > 0).then(|| s.get(count..)).flatten()
        })
        .unwrap_or(&lower);
    if let Some(suffix) = rest.strip_prefix("conn") {
        let original = name.get(name.len() - suffix.len()..).unwrap_or_default();
        let tool = original
            .strip_prefix("__")
            .or_else(|| original.strip_prefix(['-', '_', '.', ':', '/', ' ']));
        if let Some(tool) = tool.and_then(current) {
            return Some(tool);
        }
    }
    if let Some(tool) = current(name) {
        return Some(tool);
    }
    if !lower.starts_with("conn-") {
        return None;
    }
    let ends_with = |suffix: &str| {
        name.strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('_'))
    };
    TOOL_NAMES
        .iter()
        .copied()
        .filter(|tool| {
            ends_with(tool)
                || tool
                    .strip_prefix("conn_")
                    .is_some_and(|rest| ends_with(&format!("t3_{rest}")))
        })
        .max_by_key(|tool| tool.len())
}

struct Budget {
    bytes: usize,
    nodes: usize,
    exceeded: bool,
    /// The most JSON text the envelope may parse.
    limit: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            bytes: 0,
            nodes: 0,
            exceeded: false,
            limit: MAX_PARSED_BYTES,
        }
    }
}

struct Envelope {
    data: Option<Map<String, Value>>,
    failed: bool,
}

/// `readResult`: the result an envelope carries; `leaf` turns its object into data.
fn read(
    value: &Value,
    budget: &mut Budget,
    depth: usize,
    leaf: fn(&Value) -> Map<String, Value>,
) -> Envelope {
    let empty = || Envelope {
        data: None,
        failed: false,
    };
    if depth > MAX_ENVELOPE_DEPTH || budget.nodes >= MAX_ENVELOPE_NODES {
        budget.exceeded = true;
        return empty();
    }
    budget.nodes += 1;
    match value {
        Value::String(text) => {
            budget.bytes = budget.bytes.saturating_add(text.len());
            if budget.bytes > budget.limit {
                budget.exceeded = true;
                return empty();
            }
            serde_json::from_str(text)
                .ok()
                .map_or_else(empty, |value| read(&value, budget, depth + 1, leaf))
        }
        Value::Array(blocks) => {
            if blocks.len() > MAX_CONTENT_BLOCKS {
                budget.exceeded = true;
                return empty();
            }
            let mut result = empty();
            for block in blocks {
                let text = block.get("text").unwrap_or(&Value::Null);
                let next = read(text.get("text").unwrap_or(text), budget, depth + 1, leaf);
                result.data = result.data.or(next.data);
                result.failed |= next.failed;
                if budget.exceeded {
                    break;
                }
            }
            result
        }
        Value::Object(object) => {
            let failed = object.get("isError") == Some(&Value::Bool(true))
                || object.get("is_error") == Some(&Value::Bool(true))
                || object.get("_tag").and_then(Value::as_str) == Some("OrchestratorMcpFailure")
                || object.get("error").is_some_and(|value| !value.is_null());
            // Antigravity's `acp-mcp-call` puts the result after a marker in its stdout.
            let terminal = || {
                let output = object.get("output")?.as_str()?;
                let (_, result) = output.split_once(TERMINAL_OUTPUT_MARKER)?;
                Some(Cow::Owned(Value::String(result.to_owned())))
            };
            let content = object
                .get("structuredContent")
                .filter(|v| !v.is_null())
                .or_else(|| object.get("content").filter(|v| !v.is_null()))
                .map(Cow::Borrowed)
                .or_else(terminal);
            if let Some(content) = content {
                let next = read(&content, budget, depth + 1, leaf);
                Envelope {
                    data: next.data,
                    failed: failed || next.failed,
                }
            } else {
                Envelope {
                    data: Some(leaf(value)),
                    failed,
                }
            }
        }
        _ => empty(),
    }
}

fn bounded_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| s.encode_utf16().count() <= MAX_ID_LENGTH && !js_trim(s).is_empty())
}
fn js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}
fn js_trim(s: &str) -> &str {
    s.trim_matches(js_whitespace)
}
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn compact_metadata(data: &Value) -> Map<String, Value> {
    let mut output = Map::new();
    for key in ["threadId", "messageId", "taskId", "scheduledTaskId"] {
        if let Some(id) = data.get(key).and_then(bounded_id) {
            output.insert(key.into(), json!(id));
        }
    }
    if data.get("status").and_then(Value::as_str) == Some("rolled_back") {
        output.insert("status".into(), json!("rolled_back"));
    }
    for key in ["linkedCount", "unlinkedCount"] {
        if let Some(n) = data
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
        {
            output.insert(key.into(), json!(n as i64));
        }
    }
    if let Some(s) = data
        .get("sentMessage")
        .and_then(Value::as_str)
        .filter(|s| !js_trim(s).is_empty() && s.encode_utf16().count() <= SEND_TO_USER_MAX_LENGTH)
    {
        output.insert("sentMessage".into(), json!(s));
    }
    // Taken out again, checked and kept whole by `compact_dynamic_tool_output`.
    if let Some(proposal) = data.get(ORBIT_TASK_BRIEF_PROPOSAL_KEY) {
        output.insert(ORBIT_TASK_BRIEF_PROPOSAL_KEY.into(), proposal.clone());
    }
    if let Some(task) = data.get("data").and_then(read_orbit_task_row) {
        output.insert("orbitTask".into(), task);
    }
    if let Some(reference) = data.get("htmlRender").and_then(read_html_render_reference) {
        output.insert("htmlRender".into(), reference);
    }
    if let Some(app) = data
        .get(MCP_APP_OUTPUT_KEY)
        .and_then(read_mcp_app_reference)
    {
        output.insert(MCP_APP_OUTPUT_KEY.into(), app);
    }
    if let Some(id) = data.pointer("/thread/threadId").and_then(bounded_id) {
        output.insert("thread".into(), json!({"threadId": id}));
    }
    if let Some(threads) = data.get("threads").and_then(Value::as_array) {
        let batch: Option<Vec<_>> = (threads.len() <= MAX_THREADS)
            .then(|| {
                threads
                    .iter()
                    .map(|entry| {
                        entry.as_object()?;
                        let mut thread = Map::new();
                        if let Some(id) = entry.get("threadId").and_then(bounded_id) {
                            thread.insert("threadId".into(), json!(id));
                        }
                        if entry.get("status").and_then(Value::as_str) == Some("rolled_back") {
                            thread.insert("status".into(), json!("rolled_back"));
                        }
                        (!thread.is_empty()).then_some(Value::Object(thread))
                    })
                    .collect()
            })
            .flatten();
        if let Some(batch) = batch {
            output.insert("threads".into(), json!(batch));
        } else {
            output.remove("threadId");
            output.remove("status");
        }
    }
    output
}

pub fn compact_dynamic_tool_output(value: &Value) -> Option<Map<String, Value>> {
    let mut budget = Budget::default();
    let result = read(value, &mut budget, 0, compact_metadata);
    let mut output = if budget.exceeded {
        Map::new()
    } else {
        result.data.unwrap_or_default()
    };
    // A proposal is exempt from the metadata cap below: it is kept whole, under its own ceiling, or dropped whole when
    // it is not a valid proposal. A failed result keeps none.
    let proposal = output.remove(ORBIT_TASK_BRIEF_PROPOSAL_KEY);
    let proposal = if result.failed {
        None
    } else if budget.exceeded {
        read_brief_proposal(value)
    } else {
        proposal.and_then(|p| OrbitTaskBriefProposal::parse(&p).ok())
    };
    if result.failed {
        output.insert("isError".into(), json!(true));
    }
    let oversized = |output: &Map<String, Value>| {
        serde_json::to_vec(output).map_or(true, |bytes| bytes.len() > MAX_METADATA_BYTES)
    };
    if oversized(&output) {
        for key in ["threads", "threadId", "status", "orbitTask"] {
            output.remove(key);
        }
    }
    if oversized(&output)
        && let Some(app) = output
            .get_mut(MCP_APP_OUTPUT_KEY)
            .and_then(Value::as_object_mut)
    {
        app.remove("csp");
    }
    if oversized(&output) {
        output.remove(MCP_APP_OUTPUT_KEY);
    }
    if let Some(proposal) = proposal {
        output.insert(ORBIT_TASK_BRIEF_PROPOSAL_KEY.into(), proposal.to_value());
    }
    (!output.is_empty()).then_some(output)
}

/// The `orbitTaskBriefProposal` a successful result carries, in any envelope a result has (structured content, JSON
/// text, content blocks, a compact result), read with [`MAX_PROPOSAL_PARSED_BYTES`] of text instead of the generic
/// budget. `None` for a failed result, a result over that budget, text that only quotes a proposal, or a proposal the
/// contract refuses ([`OrbitTaskBriefProposal::parse`]).
#[must_use]
pub fn read_brief_proposal(value: &Value) -> Option<OrbitTaskBriefProposal> {
    let mut budget = Budget {
        limit: MAX_PROPOSAL_PARSED_BYTES,
        ..Budget::default()
    };
    let raw = |value: &Value| value.as_object().cloned().unwrap_or_default();
    let result = read(value, &mut budget, 0, raw);
    if result.failed || budget.exceeded {
        return None;
    }
    OrbitTaskBriefProposal::parse(result.data?.get(ORBIT_TASK_BRIEF_PROPOSAL_KEY)?).ok()
}

/// The task row fields an Orbit task card reads (T3's `ORBIT_TASK_CARD_FIELDS`).
const ORBIT_TASK_CARD_FIELDS: [&str; 11] = [
    "id",
    "title",
    "status",
    "attention",
    "project",
    "workspace",
    "pull_request",
    "subtask_counts",
    "created_at",
    "updated_at",
    "last_activity_at",
];

/// A task row with `subtask_counts` derived from its `subtasks` when the row carries none.
///
/// Hub `task:create` returns `subtasks` without precomputed counts. The counts follow
/// `conn-orbit`'s `normalise_omega_task`: every row adds to `total`, `running` and `reviewing`
/// both count as running, and an empty array yields zero counts. Explicit counts are kept.
#[must_use]
pub fn with_subtask_counts(row: &Value) -> Cow<'_, Value> {
    let Some(subtasks) = row
        .as_object()
        .filter(|object| !object.contains_key("subtask_counts"))
        .and_then(|object| object.get("subtasks"))
        .and_then(Value::as_array)
    else {
        return Cow::Borrowed(row);
    };
    let (mut total, mut todo, mut running, mut completed, mut failed, mut cancelled) =
        (0_i64, 0_i64, 0_i64, 0_i64, 0_i64, 0_i64);
    for subtask in subtasks {
        total += 1;
        match subtask.get("status").and_then(Value::as_str) {
            Some("todo") => todo += 1,
            Some("running" | "reviewing") => running += 1,
            Some("completed") => completed += 1,
            Some("failed") => failed += 1,
            Some("cancelled") => cancelled += 1,
            _ => {}
        }
    }
    let mut row = row.clone();
    row["subtask_counts"] = json!({
        "total": total,
        "todo": todo,
        "running": running,
        "completed": completed,
        "failed": failed,
        "cancelled": cancelled,
    });
    Cow::Owned(row)
}

/// `readOrbitTaskRow`: an Orbit task-create result's task row, cut to the card's fields.
fn read_orbit_task_row(row: &Value) -> Option<Value> {
    let row = with_subtask_counts(row);
    let object = row.as_object()?;
    let safe_id = object
        .get("id")
        .and_then(Value::as_f64)
        .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0);
    let project = object
        .get("project")
        .filter(|p| p.is_object() || p.is_array());
    let counts = object
        .get("subtask_counts")
        .filter(|c| c.is_object() || c.is_array());
    if !safe_id
        || !object.get("title").is_some_and(Value::is_string)
        || !project.is_some_and(|p| p.get("slug").is_some_and(Value::is_string))
        || counts.is_none()
    {
        return None;
    }
    let card: Map<String, Value> = ORBIT_TASK_CARD_FIELDS
        .iter()
        .filter_map(|key| object.get(*key).map(|v| ((*key).to_owned(), v.clone())))
        .collect();
    Some(Value::Object(card))
}

fn read_html_render_reference(value: &Value) -> Option<Value> {
    let id = value.get("attachmentId")?.as_str()?;
    if id.is_empty() || id.encode_utf16().count() > MAX_ID_LENGTH {
        return None;
    }
    let title = value.get("title")?.as_str()?;
    let title = String::from_utf16_lossy(
        &js_trim(title)
            .encode_utf16()
            .take(HTML_RENDER_MAX_TITLE_LENGTH)
            .collect::<Vec<_>>(),
    );
    let height = value
        .get("height")?
        .as_f64()?
        .clamp(HTML_RENDER_MIN_HEIGHT as f64, HTML_RENDER_MAX_HEIGHT as f64);
    let mut reference = json!({"attachmentId":id,"title":if title.is_empty() {"HTML"} else {&title},"height":js_number(height)});
    if let Some(entries) = value
        .get("heights")
        .and_then(Value::as_array)
        .filter(|v| !v.is_empty() && v.len() <= MAX_MEASURED_HEIGHTS)
    {
        let heights: Option<Vec<_>> = entries
            .iter()
            .map(|entry| {
                let pair = entry.as_array().filter(|p| p.len() == 2)?;
                let width = pair
                    .first()?
                    .as_f64()
                    .filter(|w| w.fract() == 0.0 && (1.0..=10_000.0).contains(w))?;
                let height = pair
                    .get(1)?
                    .as_f64()?
                    .clamp(HTML_RENDER_MIN_HEIGHT as f64, HTML_RENDER_MAX_HEIGHT as f64);
                Some((width as i64, js_number(height)))
            })
            .collect();
        if let Some(mut heights) = heights {
            heights.sort_by_key(|(width, _)| *width);
            reference["heights"] = json!(heights);
        }
    }
    Some(reference)
}

fn read_mcp_app_reference(value: &Value) -> Option<Value> {
    let attachment = value.get("attachmentId").and_then(bounded_id)?;
    let server = value.get("server").and_then(bounded_id)?;
    let tool = value.get("tool").and_then(bounded_id)?;
    let uri = value.get("resourceUri")?.as_str().filter(|s| {
        s.encode_utf16().count() <= MAX_RESOURCE_URI_LENGTH && s.starts_with("ui://")
    })?;
    let mut app = json!({"attachmentId":attachment,"server":server,"tool":tool,"resourceUri":uri});
    let mut csp = Map::new();
    for key in [
        "connectDomains",
        "resourceDomains",
        "frameDomains",
        "baseUriDomains",
    ] {
        if let Some(domains) = value
            .get("csp")
            .and_then(|v| v.get(key))
            .and_then(Value::as_array)
        {
            let domains: Vec<_> = domains
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| valid_domain(s))
                .take(MAX_DOMAINS)
                .collect();
            if !domains.is_empty() {
                csp.insert(key.into(), json!(domains));
            }
        }
    }
    if !csp.is_empty() {
        app["csp"] = json!(csp);
    }
    let mut permissions = Map::new();
    for key in ["camera", "microphone", "geolocation", "clipboardWrite"] {
        if value
            .get("permissions")
            .and_then(|v| v.get(key))
            .is_some_and(Value::is_object)
        {
            permissions.insert(key.into(), json!({}));
        }
    }
    if !permissions.is_empty() {
        app["permissions"] = json!(permissions);
    }
    if let Some(border) = value.get("prefersBorder").and_then(Value::as_bool) {
        app["prefersBorder"] = json!(border);
    }
    Some(app)
}
fn valid_domain(domain: &str) -> bool {
    if domain.len() > MAX_ID_LENGTH {
        return false;
    }
    let Some((scheme, host)) = domain.split_once("://") else {
        return false;
    };
    if !["http", "https", "ws", "wss"].contains(&scheme.to_ascii_lowercase().as_str()) {
        return false;
    }
    let host = match host.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.len() <= 5 && port.bytes().all(|c| c.is_ascii_digit()) =>
        {
            host
        }
        Some(_) => return false,
        None => host,
    };
    host.strip_prefix("*.")
        .unwrap_or(host)
        .split('.')
        .all(|part| {
            !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

pub fn claude_name_part(name: &str) -> String {
    name.encode_utf16()
        .map(|unit| {
            char::from_u32(u32::from(unit))
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                .unwrap_or('_')
        })
        .collect()
}

pub fn claude_prefix(server: &str) -> String {
    let name = claude_name_part(server);
    let name = if server.starts_with("claude.ai ") {
        name.split('_')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("_")
    } else {
        name
    };
    format!("mcp__{name}__")
}

pub fn claude_name(server: &str, tool: &str) -> String {
    format!("{}{}", claude_prefix(server), claude_name_part(tool))
}

pub fn html_render_from_tool_item(item: &Value) -> Option<Value> {
    let name = item.get("toolName")?.as_str()?;
    html_render_reference(name, item.get("output")?)
}

pub fn html_render_reference(name: &str, output: &Value) -> Option<Value> {
    if name != "execute" && resolve_conn_mcp_tool_id(name) != Some("html_render") {
        return None;
    }
    let mut output = compact_dynamic_tool_output(output)?;
    if output.get("isError") == Some(&Value::Bool(true)) {
        return None;
    }
    output.remove("htmlRender")
}

/// `previewRecordingIdFromToolItem`: the thread-owned file `preview_recording_stop` stored
/// for the agent.
pub fn preview_recording_id_from_tool_item(item: &Value) -> Option<String> {
    let name = item.get("toolName")?.as_str()?;
    if resolve_conn_mcp_tool_id(name) != Some("preview_recording_stop") {
        return None;
    }
    let mut budget = Budget::default();
    let raw = |value: &Value| value.as_object().cloned().unwrap_or_default();
    let result = read(item.get("output")?, &mut budget, 0, raw);
    if result.failed || budget.exceeded {
        return None;
    }
    bounded_id(result.data?.get("id")?).map(str::to_owned)
}

/// `compactT3McpToolOutput`: the compact result a Conn MCP tool carries on its turn item, with
/// every field clients, summaries and attachment retention read. `None` for another tool.
pub fn compact_conn_mcp_tool_output(tool_name: &str, value: &Value) -> Option<Map<String, Value>> {
    let resolved = resolve_conn_mcp_tool_id(tool_name)?;
    let mut compact = compact_dynamic_tool_output(value);
    let failed = compact
        .as_ref()
        .is_some_and(|c| c.get("isError") == Some(&Value::Bool(true)));
    if resolved == "preview_recording_stop"
        && !failed
        && let Some(id) =
            preview_recording_id_from_tool_item(&json!({"toolName": resolved, "output": value}))
    {
        compact
            .get_or_insert_with(Map::new)
            .insert("id".into(), json!(id));
    }
    compact
}

pub fn output_app_reference(output: &Value) -> Option<Value> {
    compact_dynamic_tool_output(output)?.remove(MCP_APP_OUTPUT_KEY)
}

pub fn mcp_app_from_tool_item(item: &Value) -> Option<Value> {
    mcp_app_reference(item.get("toolName")?.as_str()?, item.get("output")?)
}

pub fn mcp_app_reference(name: &str, output: &Value) -> Option<Value> {
    let mut output = compact_dynamic_tool_output(output)?;
    let app = output.remove(MCP_APP_OUTPUT_KEY)?;
    let server = app.get("server")?.as_str()?;
    let tool = app.get("tool")?.as_str()?;
    (name == format!("{server}.{tool}") || name == claude_name(server, tool)).then_some(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Hub `task:create` row: `subtasks`, no `subtask_counts`.
    fn hub_row(subtasks: Value) -> Value {
        json!({
            "id": 6120,
            "parent_id": null,
            "project": { "id": 78, "slug": "orbit", "name": "Orbit", "code": "ORB" },
            "instance_id": null,
            "start_waiting": null,
            "title": "Receipt counts",
            "brief": "a long brief the card never shows",
            "status": "backlog",
            "mode": "automatic",
            "pull_request": null,
            "needs_attention": false,
            "attention": null,
            "deliverables": null,
            "subtasks": subtasks,
            "todo_readiness": null,
            "created_at": "2026-12-18T09:00:00+00:00",
            "updated_at": "2026-12-18T09:00:00+00:00",
        })
    }

    fn mixed_subtasks() -> Value {
        json!([
            { "id": 1, "position": 0, "status": "todo" },
            { "id": 2, "position": 1, "status": "running" },
            { "id": 3, "position": 2, "status": "reviewing" },
            { "id": 4, "position": 3, "status": "completed" },
            { "id": 5, "position": 4, "status": "failed" },
            { "id": 6, "position": 5, "status": "cancelled" },
            { "id": 7, "position": 6, "status": "backlog" },
        ])
    }

    const MIXED_COUNTS: &str =
        r#"{"total":7,"todo":1,"running":2,"completed":1,"failed":1,"cancelled":1}"#;
    const ZERO_COUNTS: &str =
        r#"{"total":0,"todo":0,"running":0,"completed":0,"failed":0,"cancelled":0}"#;

    fn counts(text: &str) -> Value {
        serde_json::from_str(text).expect("counts")
    }

    #[test]
    fn hub_task_create_receipts_derive_counts_before_the_cut() {
        for (subtasks, expected) in [(json!([]), ZERO_COUNTS), (mixed_subtasks(), MIXED_COUNTS)] {
            let body = json!({ "data": hub_row(subtasks) });
            for raw in [
                body.clone(),
                json!({ "structuredContent": body.clone() }),
                json!([{ "type": "text", "text": body.to_string() }]),
            ] {
                let compact = compact_dynamic_tool_output(&raw).expect("compact receipt");
                let task = &compact["orbitTask"];
                assert_eq!(task["subtask_counts"], counts(expected), "{raw}");
                assert_eq!(task["id"], 6120);
                let keys: Vec<_> = task.as_object().expect("row").keys().cloned().collect();
                assert!(
                    keys.iter()
                        .all(|key| ORBIT_TASK_CARD_FIELDS.contains(&key.as_str())),
                    "{keys:?}"
                );
                assert!(task.get("subtasks").is_none() && task.get("brief").is_none());
            }
        }
    }

    #[test]
    fn explicit_counts_win_and_failures_or_quotes_make_no_task() {
        let mut row = hub_row(mixed_subtasks());
        row["subtask_counts"] = json!({ "total": 9 });
        let compact = compact_dynamic_tool_output(&json!({ "data": row })).expect("compact");
        assert_eq!(
            compact["orbitTask"]["subtask_counts"],
            json!({ "total": 9 })
        );

        let body = json!({ "data": hub_row(mixed_subtasks()) });
        let failed = json!({ "isError": true, "structuredContent": body });
        // The compact receipt keeps the failure flag, so every reader still rejects it.
        let compact = compact_dynamic_tool_output(&failed).expect("compact failure");
        assert_eq!(compact.get("isError"), Some(&json!(true)));
        let quoted = json!([{ "type": "text", "text": format!("Created {body}") }]);
        assert!(compact_dynamic_tool_output(&quoted).is_none());

        // A row with neither counts nor subtasks still makes no task.
        let mut bare = hub_row(json!([]));
        bare.as_object_mut().expect("row").remove("subtasks");
        assert!(compact_dynamic_tool_output(&json!({ "data": bare })).is_none());
    }

    /// A proposal with `subtasks` subtasks, each slice `slice` characters long.
    fn brief_proposal(subtasks: usize, slice: usize) -> Value {
        json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": "adc09b33a9de0c95ed4b6efb506a56494ee1a947",
            "title": "Brief proposal compaction",
            "problem": ["Compaction drops proposals."],
            "expected_outcome": ["Proposals survive compaction whole."],
            "guardrails": [{"kind": "must_hold", "text": "Never truncate a proposal."}],
            "subtasks": (0..subtasks).map(|i| json!({
                "title": format!("Subtask {i}"),
                "slice": "s".repeat(slice),
                "deliverables": [{"type": "command", "id": "tests", "description": "Run tests", "command": "cargo test"}]
            })).collect::<Vec<_>>(),
        })
    }

    /// The envelopes a Station result reaches compaction in.
    fn envelopes(body: &Value) -> Vec<Value> {
        let text = body.to_string();
        vec![
            body.clone(),
            json!(text.clone()),
            json!({"content": [{"type": "text", "text": text}], "structuredContent": body, "isError": false}),
            json!([{"type": "text", "text": text}]),
            json!({"content": [{"type": "text", "text": text}]}),
            json!({"output": format!("Command output:\n{TERMINAL_OUTPUT_MARKER}{}", json!({"structuredContent": body}))}),
        ]
    }

    #[test]
    fn brief_proposal_round_trips_through_compaction_in_every_envelope() {
        // Small, over the 8 KiB metadata cap, and over the 16 KiB parse budget as text.
        for (subtasks, slice) in [(2, 10), (2, 5_000), (20, 1_500)] {
            let proposal = OrbitTaskBriefProposal::parse(&brief_proposal(subtasks, slice))
                .expect("valid proposal");
            let body = json!({
                ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value(),
                "message": "Proposed; nothing was created in Hub.",
            });
            for raw in envelopes(&body) {
                let compact = compact_dynamic_tool_output(&raw)
                    .unwrap_or_else(|| panic!("{subtasks}x{slice}: no compact output"));
                assert_eq!(
                    compact.get(ORBIT_TASK_BRIEF_PROPOSAL_KEY),
                    Some(&proposal.to_value()),
                    "{subtasks}x{slice}"
                );
                // Never a task: the compact result carries no task, task id or failure.
                for key in ["orbitTask", "taskId", "isError", "message"] {
                    assert!(compact.get(key).is_none(), "{key}");
                }
                assert_eq!(read_brief_proposal(&raw).as_ref(), Some(&proposal));
                // A compact result replays: compacting it again reads the same proposal.
                let again = compact_dynamic_tool_output(&Value::Object(compact.clone()));
                assert_eq!(again, Some(compact));
            }
        }
    }

    #[test]
    fn brief_proposal_keeps_other_metadata_and_its_ceiling() {
        // The proposal does not crowd out the metadata the generic cap keeps.
        let proposal = OrbitTaskBriefProposal::parse(&brief_proposal(2, 5_000)).expect("valid");
        let body =
            json!({ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value(), "threadId": "thread-1"});
        let compact = compact_dynamic_tool_output(&body).expect("compact");
        assert_eq!(compact["threadId"], "thread-1");
        assert_eq!(compact[ORBIT_TASK_BRIEF_PROPOSAL_KEY], proposal.to_value());

        // Over the proposal ceiling: refused whole by the contract, never kept cut down.
        let oversized = brief_proposal(50, 1_500);
        assert!(OrbitTaskBriefProposal::parse(&oversized).is_err());
        for raw in envelopes(&json!({ORBIT_TASK_BRIEF_PROPOSAL_KEY: oversized})) {
            assert!(
                compact_dynamic_tool_output(&raw)
                    .is_none_or(|c| !c.contains_key(ORBIT_TASK_BRIEF_PROPOSAL_KEY))
            );
            assert!(read_brief_proposal(&raw).is_none());
        }
        // An envelope over the proposal text budget holds no proposal either.
        let padded = json!([{"type": "text", "text": json!({
            ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value(),
            "padding": "p".repeat(MAX_PROPOSAL_PARSED_BYTES),
        }).to_string()}]);
        assert!(read_brief_proposal(&padded).is_none());
        // A malformed proposal is not kept.
        let mut malformed = proposal.to_value();
        malformed["base_commit"] = json!("adc09b33");
        assert!(
            compact_dynamic_tool_output(&json!({ORBIT_TASK_BRIEF_PROPOSAL_KEY: malformed}))
                .is_none()
        );
    }

    #[test]
    fn brief_proposal_failed_or_quoted_output_keeps_none() {
        let proposal = OrbitTaskBriefProposal::parse(&brief_proposal(2, 10)).expect("valid");
        let body = json!({ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value()});
        for failed in [
            json!({"isError": true, "structuredContent": body}),
            json!([{"type": "text", "text": body.to_string()}, {"type": "text", "text": "{\"isError\":true}"}]),
            json!({"error": "boom", ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value()}),
        ] {
            assert_eq!(
                compact_dynamic_tool_output(&failed),
                Some(Map::from_iter([("isError".to_owned(), json!(true))])),
                "{failed}"
            );
            assert!(read_brief_proposal(&failed).is_none());
        }
        let quoted = json!([{"type": "text", "text": format!("Proposed {body}")}]);
        assert!(compact_dynamic_tool_output(&quoted).is_none());
        assert!(read_brief_proposal(&quoted).is_none());
        // A proposal is never read as a task, nor a task row as a proposal.
        let compact =
            compact_dynamic_tool_output(&json!({"data": hub_row(json!([]))})).expect("task");
        assert!(!compact.contains_key(ORBIT_TASK_BRIEF_PROPOSAL_KEY));
        assert!(compact.contains_key("orbitTask"));
    }

    #[test]
    fn brief_proposal_tool_resolves_by_its_own_name() {
        use crate::brief_proposal::BRIEF_PROPOSAL_TOOL;
        for name in [
            "mcp__conn__propose_orbit_task_brief",
            "conn.propose_orbit_task_brief",
            "propose_orbit_task_brief",
        ] {
            assert_eq!(
                resolve_conn_mcp_tool_id(name),
                Some(BRIEF_PROPOSAL_TOOL),
                "{name}"
            );
        }
        assert_eq!(
            resolve_conn_mcp_tool_id("mcp__orbit__propose_orbit_task_brief"),
            None
        );
    }

    #[test]
    fn compact_conn_mcp_output_keeps_metadata_and_a_recording_id() {
        let output = json!({"sentMessage": "Draft", "message": "Shown to the user."}).to_string();
        assert_eq!(
            json!(compact_conn_mcp_tool_output(
                "conn.send_to_user",
                &json!(output)
            )),
            json!({"sentMessage": "Draft"})
        );
        assert_eq!(
            json!(compact_conn_mcp_tool_output(
                "conn.preview_recording_stop",
                &json!({"structuredContent": {"id": "thread-rec-1", "path": "/tmp/rec.webm"}})
            )),
            json!({"id": "thread-rec-1"})
        );
        assert_eq!(
            json!(compact_conn_mcp_tool_output(
                "conn.preview_recording_stop",
                &json!({"isError": true, "id": "ignored"})
            )),
            json!({"isError": true})
        );
        assert_eq!(
            compact_conn_mcp_tool_output("other.send_to_user", &json!(output)),
            None
        );
    }

    #[test]
    fn keeps_only_metadata_and_preserves_failures_across_envelopes() {
        let metadata = json!({"threadId":"thread-1", "messageId":"message-1"});
        for output in [
            metadata.clone(),
            json!({"structuredContent":metadata, "content":"private"}),
            json!([{ "text":metadata.to_string() }]),
        ] {
            assert_eq!(
                compact_dynamic_tool_output(&output),
                metadata.as_object().cloned()
            );
        }
        let failed = json!([{ "text":metadata.to_string() }, { "text":"{\"isError\":true}" }]);
        assert_eq!(
            json!(compact_dynamic_tool_output(&failed)),
            json!({"threadId":"thread-1", "messageId":"message-1", "isError":true})
        );
        assert!(
            compact_dynamic_tool_output(&json!([{ "text":"{}" }, { "text":metadata.to_string() }]))
                .is_none()
        );
    }

    #[test]
    fn html_references_use_the_shared_resolver_and_normalizer() {
        let output = json!({"htmlRender":{"attachmentId":"page", "title":" Page ", "height":1}});
        for name in [
            "mcp__conn__html_render",
            "conn-thread_1_html_render",
            "execute",
        ] {
            assert_eq!(
                html_render_from_tool_item(&json!({"toolName":name,"output":output})),
                Some(
                    json!({"attachmentId":"page", "title":"Page", "height":HTML_RENDER_MIN_HEIGHT})
                )
            );
        }
        // `htmlRender.test.ts`: Antigravity's `acp-mcp-call` wraps the result in its stdout.
        let terminal = json!({
            "output": format!(
                "Created At: 2026-11-19T02:54:02Z\nCommand exited with code 0.\n\nCommand output:\n{}\r\n",
                json!({"content": [], "structuredContent": output, "isError": false})
            ),
            "exit_code": 0,
        });
        assert_eq!(
            html_render_from_tool_item(&json!({"toolName":"conn.html_render","output":terminal})),
            Some(json!({"attachmentId":"page", "title":"Page", "height":HTML_RENDER_MIN_HEIGHT}))
        );
        assert!(
            html_render_from_tool_item(&json!({"toolName":"html_preview","output":output}))
                .is_none()
        );
        assert_eq!(
            resolve_conn_mcp_tool_id("conn-thread_opencode2-adapter_delegate_task"),
            Some("delegate_task")
        );
        assert_eq!(
            resolve_conn_mcp_tool_id("mcp__another-server__delegate_task"),
            None
        );
    }

    #[test]
    fn the_retired_server_names_do_not_resolve() {
        for name in [
            "mcp__conn__html_render",
            "conn.html_render",
            "mcp_conn_html_render",
            "conn-thread_1_html_render",
        ] {
            assert_eq!(
                resolve_conn_mcp_tool_id(name),
                Some("html_render"),
                "{name}"
            );
        }
        for name in [
            "mcp__t3-code__html_render",
            "mcp__t3_code_direct__html_render",
            "t3-code.html_render",
            "t3code:html_render",
            "mcp_t3_code_html_render",
            "t3-code-thread_1_html_render",
        ] {
            assert_eq!(resolve_conn_mcp_tool_id(name), None, "{name}");
        }
    }
}
