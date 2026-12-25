//! The task an Orbit task-create tool call made, for the timeline's task card
//! (`packages/client-runtime/src/orbitGateway/taskReceipt.ts`).
//!
//! The gate is the tool's own name, never its title or its output text: a friendly title, or a
//! result that quotes a task, makes no card. Another tool's `orbitTask` (a task-show result keeps
//! its row the same way) makes none either.

use serde_json::{Map, Value};

/// The fields of a task row the card reads (`ORBIT_TASK_CARD_FIELDS`).
const CARD_FIELDS: [&str; 11] = [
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

/// How deep a result may wrap its row (a JSON string in a content block in a structured result).
const MAX_WRAPS: usize = 4;

/// Whether a tool is Orbit's task-create. Claude Code names it `mcp__orbit__task-create`; other
/// providers say `orbit.task-create` or `orbit:task_create`.
#[must_use]
pub fn is_orbit_task_create_tool(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("mcp__").unwrap_or(&lower);
    let Some(rest) = rest.strip_prefix("orbit") else {
        return false;
    };
    let rest = match rest.strip_prefix("__") {
        Some(rest) => rest,
        None => {
            let trimmed = rest
                .trim_start_matches(|c: char| matches!(c, '.' | '/' | ':') || c.is_whitespace());
            if trimmed.len() == rest.len() {
                return false;
            }
            trimmed
        }
    };
    matches!(rest, "task-create" | "task_create")
}

/// The row of a task-create result, as a result may wrap it: the wire's compact `{ orbitTask }`,
/// the Gateway's `{ data }`, JSON text, or MCP content blocks.
fn unwrap_row(output: &Value, wraps: usize) -> Option<&Value> {
    if wraps > MAX_WRAPS {
        return None;
    }
    match output {
        Value::Object(record) => {
            if let Some(data) = record.get("data") {
                return Some(data);
            }
            if let Some(row) = record.get("orbitTask") {
                return Some(row);
            }
            let inner = record
                .get("structuredContent")
                .or_else(|| record.get("content"))?;
            unwrap_row(inner, wraps + 1)
        }
        _ => None,
    }
}

/// Parses JSON text a result carries, whole or inside its first content block. `unwrap_row` cannot
/// lend a row out of text it parses, so the caller reads that case through here.
fn parse_text(output: &Value, wraps: usize) -> Option<Value> {
    if wraps > MAX_WRAPS {
        return None;
    }
    match output {
        Value::String(text) => serde_json::from_str(text).ok(),
        Value::Array(blocks) => {
            let text = blocks
                .iter()
                .find_map(|block| block.get("text").and_then(Value::as_str))?;
            serde_json::from_str(text).ok()
        }
        Value::Object(record) => {
            let inner = record
                .get("structuredContent")
                .or_else(|| record.get("content"))?;
            parse_text(inner, wraps + 1)
        }
        _ => None,
    }
}

/// A row Orbit could have made: a whole-number id, a title, a project slug and subtask counts
/// (`readOrbitTaskRow`), cut to the fields the card reads.
/// A row without counts takes them from its `subtasks`, as Hub `task:create` returns it.
fn card_row(row: &Value) -> Option<Value> {
    let row = conn_contract::tool_output::with_subtask_counts(row);
    let object = row.as_object()?;
    let whole_id = object.get("id").is_some_and(|id| {
        id.is_i64()
            || id.is_u64()
            || id
                .as_f64()
                .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
    });
    let has_slug = object
        .get("project")
        .and_then(|project| project.get("slug"))
        .is_some_and(Value::is_string);
    let has_counts = object
        .get("subtask_counts")
        .is_some_and(|counts| counts.is_object() || counts.is_array());
    if !whole_id || !object.get("title").is_some_and(Value::is_string) || !has_slug || !has_counts {
        return None;
    }
    let card: Map<String, Value> = CARD_FIELDS
        .iter()
        .filter_map(|key| {
            object
                .get(*key)
                .map(|value| ((*key).to_owned(), value.clone()))
        })
        .collect();
    Some(Value::Object(card))
}

/// The task row a task-create tool call made, or `None` for any other tool, a failed call, or a
/// result that holds no task. `output` is the tool item's output as the server wrote it.
#[must_use]
pub fn orbit_task_create_row(tool_name: &str, output: &Value) -> Option<Value> {
    if !is_orbit_task_create_tool(tool_name) {
        return None;
    }
    if output.get("isError").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(row) = unwrap_row(output, 0) {
        return card_row(row);
    }
    let parsed = parse_text(output, 0)?;
    card_row(unwrap_row(&parsed, 0)?)
}

/// Whether a tool is Conn's own `propose_orbit_task_brief`, in any spelling a provider gives it.
#[must_use]
pub fn is_brief_proposal_tool(name: &str) -> bool {
    conn_contract::tool_output::resolve_conn_mcp_tool_id(name)
        == Some(conn_contract::brief_proposal::BRIEF_PROPOSAL_TOOL)
}

/// The brief proposal a `propose_orbit_task_brief` call returned, as the server wrote its output: the full result,
/// its text, or the compact `{ orbitTaskBriefProposal }` a saved or replayed item keeps. `None` for any other tool
/// (an Orbit task-create among them), a failed call, text that only quotes a proposal, or a proposal the contract
/// refuses. A proposal is never a task: it makes no task card and no task link ([`ThreadTaskLinks`]).
#[must_use]
pub fn orbit_task_brief_proposal(
    tool_name: &str,
    output: &Value,
) -> Option<conn_contract::brief_proposal::OrbitTaskBriefProposal> {
    if !is_brief_proposal_tool(tool_name) {
        return None;
    }
    conn_contract::tool_output::read_brief_proposal(output)
}

/// Task receipts survive replacement of the visible conversation by a bounded snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct ThreadTaskLinks {
    pub links: std::collections::BTreeMap<i64, String>,
    history: Option<TaskLinkHistory>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
struct TaskLinkHistory {
    snapshot: String,
    next: Option<String>,
    // Previously seen links stay available until the new snapshot's history confirms or removes them.
    unconfirmed: std::collections::BTreeSet<i64>,
}

impl ThreadTaskLinks {
    pub(crate) fn begin_snapshot(&mut self, cursor: Option<&str>) {
        let Some(cursor) = cursor else {
            *self = Self::default();
            return;
        };
        if self
            .history
            .as_ref()
            .is_none_or(|history| history.snapshot != cursor)
        {
            self.history = Some(TaskLinkHistory {
                snapshot: cursor.to_owned(),
                next: Some(cursor.to_owned()),
                unconfirmed: self.links.keys().copied().collect(),
            });
        }
    }

    pub(crate) fn observe_entry(&mut self, entry: &crate::TimelineEntry) {
        if let crate::TimelineEntry::OrbitTask { task, .. } = entry {
            self.observe(task);
        }
    }

    fn observe(&mut self, task: &Value) {
        if let (Some(id), Some(title)) = (task["id"].as_i64(), task["title"].as_str()) {
            self.links.insert(id, title.to_owned());
            if let Some(history) = &mut self.history {
                history.unconfirmed.remove(&id);
            }
        }
    }

    #[must_use]
    pub fn next_page(&self) -> Option<(&str, &str)> {
        let history = self.history.as_ref()?;
        Some((&history.snapshot, history.next.as_deref()?))
    }

    /// Records only receipts. The transcript keeps its own page cursor and scroll position.
    pub fn apply_page(
        &mut self,
        snapshot: &str,
        cursor: &str,
        page: conn_contract::OrchestrationV2ThreadHistoryPage,
    ) -> bool {
        if self.next_page() != Some((snapshot, cursor))
            || (page.has_more_history
                && page
                    .next_cursor
                    .as_deref()
                    .is_none_or(|next| next == cursor))
        {
            return false;
        }
        for row in page.items {
            if let conn_contract::OrchestrationV2ThreadProjectionTurnItemsItem::DynamicTool(tool) =
                row.item
                && let Some(task) = completed_task_row(&tool)
            {
                self.observe(&task);
            }
        }
        if let Some(history) = &mut self.history {
            history.next = page.next_cursor.filter(|_| page.has_more_history);
            if history.next.is_none() {
                for id in std::mem::take(&mut history.unconfirmed) {
                    self.links.remove(&id);
                }
            }
        }
        true
    }
}

pub(crate) fn completed_task_row(
    item: &conn_contract::OrchestrationV2TurnItemDynamicTool,
) -> Option<Value> {
    if item.status != conn_contract::OrchestrationV2TurnItemStatus::Completed {
        return None;
    }
    orbit_task_create_row(item.tool_name.as_deref()?, item.output.as_ref()?.as_ref()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    /// A proposal for `propose_orbit_task_brief`, with `subtasks` subtasks of `slice` characters each.
    fn brief_proposal_body(subtasks: usize, slice: usize) -> Value {
        let proposal = json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": "adc09b33a9de0c95ed4b6efb506a56494ee1a947",
            "title": "Brief proposal reader",
            "problem": ["Feeds cannot rebuild proposals."],
            "expected_outcome": ["Proposals survive restarts."],
            "guardrails": [{"kind": "decided", "text": "Never a task."}],
            "subtasks": (0..subtasks).map(|i| json!({
                "title": format!("Subtask {i}"), "slice": "s".repeat(slice),
                "deliverables": [{"type": "command", "id": "tests", "description": "Run tests", "command": "cargo test"}]
            })).collect::<Vec<_>>(),
        });
        let proposal = conn_contract::brief_proposal::OrbitTaskBriefProposal::parse(&proposal)
            .expect("valid proposal")
            .to_value();
        json!({"orbitTaskBriefProposal": proposal, "message": "Proposal shown in this thread."})
    }

    #[test]
    fn brief_proposal_reads_from_every_shape_and_replays_compacted() {
        let name = "mcp__conn__propose_orbit_task_brief";
        // Small, and over the generic 16 KiB text budget.
        for (subtasks, slice) in [(2, 10), (0, 1), (1, 10), (20, 1_500)] {
            let body = brief_proposal_body(subtasks, slice);
            let text = body.to_string();
            let compacted = Value::Object(
                conn_contract::tool_output::compact_dynamic_tool_output(
                    &json!({"content": [{"type": "text", "text": text.clone()}], "structuredContent": body.clone()}),
                )
                .expect("compact"),
            );
            // Saved and restored, as a reopened thread reads it.
            let restored: Value =
                serde_json::from_slice(&serde_json::to_vec(&compacted).expect("save"))
                    .expect("restore");
            for shape in [
                body.clone(),
                Value::String(text.clone()),
                json!({ "content": [{ "type": "text", "text": text }] }),
                json!({ "structuredContent": body.clone() }),
                compacted,
                restored,
            ] {
                let proposal = orbit_task_brief_proposal(name, &shape)
                    .unwrap_or_else(|| panic!("{subtasks}x{slice}"));
                assert_eq!(proposal.to_value(), body["orbitTaskBriefProposal"]);
                let checklist = proposal.submission_objectives();
                assert_eq!(checklist.len(), subtasks);
                assert_eq!(proposal.readiness.ready, subtasks > 0, "{subtasks}");
                for (i, item) in checklist.iter().enumerate() {
                    assert_eq!(item.position as usize, i + 1);
                    assert_eq!(item.verify_command.as_deref(), Some("cargo test"));
                }
                // Never a task card, under any name.
                assert!(orbit_task_create_row(name, &shape).is_none());
                assert!(orbit_task_create_row("mcp__orbit__task-create", &shape).is_none());
            }
        }
    }

    #[test]
    fn brief_proposal_needs_its_own_tool_and_a_good_result() {
        let body = brief_proposal_body(2, 10);
        for name in [
            "conn.propose_orbit_task_brief",
            "propose_orbit_task_brief",
            "mcp__conn__propose_orbit_task_brief",
        ] {
            assert!(orbit_task_brief_proposal(name, &body).is_some(), "{name}");
        }
        for name in [
            "mcp__orbit__task-create",
            "mcp__other__propose_orbit_task_brief",
            "Propose a brief",
            "",
        ] {
            assert!(orbit_task_brief_proposal(name, &body).is_none(), "{name}");
        }
        let name = "mcp__conn__propose_orbit_task_brief";
        let mut failed = body.clone();
        failed["isError"] = json!(true);
        assert!(orbit_task_brief_proposal(name, &failed).is_none());
        let compacted_failure = Value::Object(
            conn_contract::tool_output::compact_dynamic_tool_output(&failed).expect("compact"),
        );
        assert!(orbit_task_brief_proposal(name, &compacted_failure).is_none());
        let quoted = json!({ "content": [{ "type": "text", "text": format!("Proposed {body}") }] });
        assert!(orbit_task_brief_proposal(name, &quoted).is_none());
        // Oversized or malformed proposals are refused whole, never cut down.
        let mut oversized = brief_proposal_body(2, 10);
        oversized["orbitTaskBriefProposal"]["subtasks"] = json!(
            (0..50)
                .map(|i| json!({
                    "title": format!("S{i}"), "slice": "s".repeat(1_500),
                    "deliverables": [{"type": "review", "id": "r", "description": "Review"}]
                }))
                .collect::<Vec<_>>()
        );
        oversized["orbitTaskBriefProposal"]
            .as_object_mut()
            .expect("proposal")
            .remove("readiness");
        assert!(orbit_task_brief_proposal(name, &oversized).is_none());
        let mut claimed = body;
        claimed["orbitTaskBriefProposal"]["readiness"] = json!({"ready": false, "issues": []});
        assert!(orbit_task_brief_proposal(name, &claimed).is_none());
    }

    #[test]
    fn hub_task_create_rows_derive_counts_raw_and_compacted() {
        let name = "mcp__orbit__task-create";
        for (subtasks, expected) in [(json!([]), ZERO_COUNTS), (mixed_subtasks(), MIXED_COUNTS)] {
            let body = json!({ "data": hub_row(subtasks) });
            let text = body.to_string();
            let compacted = Value::Object(
                conn_contract::tool_output::compact_dynamic_tool_output(&body).expect("compact"),
            );
            for shape in [
                body.clone(),
                Value::String(text.clone()),
                json!({ "content": [{ "type": "text", "text": text }] }),
                json!({ "structuredContent": body.clone() }),
                compacted,
            ] {
                let card = orbit_task_create_row(name, &shape).unwrap_or_else(|| panic!("{shape}"));
                assert_eq!(card["subtask_counts"], counts(expected), "{shape}");
                assert!(card.get("subtasks").is_none() && card.get("brief").is_none());
                assert!(
                    card.as_object()
                        .expect("card")
                        .keys()
                        .all(|k| CARD_FIELDS.contains(&k.as_str()))
                );
            }
        }
    }

    #[test]
    fn hub_rows_keep_explicit_counts_and_the_guards() {
        let name = "mcp__orbit__task-create";
        let mut explicit = hub_row(mixed_subtasks());
        explicit["subtask_counts"] = row()["subtask_counts"].clone();
        let card = orbit_task_create_row(name, &json!({ "data": explicit })).expect("card");
        assert_eq!(card["subtask_counts"], row()["subtask_counts"]);

        let body = json!({ "data": hub_row(mixed_subtasks()) });
        let mut failed = body.clone();
        failed["isError"] = json!(true);
        assert!(orbit_task_create_row(name, &failed).is_none());
        let quoted = json!({ "content": [{ "type": "text", "text": format!("Created {body}") }] });
        assert!(orbit_task_create_row(name, &quoted).is_none());
        assert!(orbit_task_create_row("mcp__orbit__task-show", &body).is_none());
    }

    #[test]
    fn saved_history_replays_a_hub_receipt() {
        let card = orbit_task_create_row(
            "orbit.task-create",
            &json!({ "data": hub_row(mixed_subtasks()) }),
        )
        .expect("card");
        let mut index = ThreadTaskLinks::default();
        index.observe(&card);
        let saved = serde_json::to_vec(&index).expect("save");
        let reopened: ThreadTaskLinks = serde_json::from_slice(&saved).expect("restore");
        assert_eq!(
            reopened.links.get(&6120).map(String::as_str),
            Some("Receipt counts")
        );
        // A replayed compact receipt reads the same card the live one did.
        let replay = json!({ "orbitTask": card.clone() });
        assert_eq!(
            orbit_task_create_row("orbit.task-create", &replay),
            Some(card)
        );
    }

    fn row() -> Value {
        json!({
            "id": 5753,
            "title": "Executor slice 4",
            "status": "todo",
            "attention": null,
            "project": { "id": 78, "slug": "orbit", "name": "Orbit", "code": "ORB" },
            "workspace": null,
            "pull_request": null,
            "subtask_counts": { "total": 3, "todo": 3, "running": 0, "completed": 0, "failed": 0, "cancelled": 0 },
            "created_at": "2026-11-17T11:30:00+00:00",
            "updated_at": "2026-11-17T11:30:00+00:00",
            "last_activity_at": null,
        })
    }

    #[test]
    fn saved_task_history_resumes_and_removes_links_absent_after_rollback() {
        let page = |next: Option<&str>| {
            conn_contract::from_json(json!({
            "snapshotSequence":10, "items":[], "hasMoreHistory":next.is_some(), "nextCursor":next
        })).expect("history page")
        };
        let mut index = ThreadTaskLinks::default();
        index.observe(&row());
        index.begin_snapshot(Some("initial"));
        assert!(index.apply_page("initial", "initial", page(Some("older"))));
        let saved = serde_json::to_vec(&index).expect("save progress");
        let mut reopened: ThreadTaskLinks =
            serde_json::from_slice(&saved).expect("restore progress");
        reopened.begin_snapshot(Some("initial"));
        assert!(reopened.links.contains_key(&5753));
        assert_eq!(reopened.next_page(), Some(("initial", "older")));
        // The existing receipt is still present in the live window.
        reopened.observe(&row());
        assert!(reopened.apply_page("initial", "older", page(None)));
        reopened.begin_snapshot(Some("initial"));
        assert_eq!(reopened.next_page(), None);
        assert!(reopened.links.contains_key(&5753));
        reopened.begin_snapshot(Some("rolled-back"));
        assert!(reopened.apply_page("rolled-back", "rolled-back", page(None)));
        assert!(reopened.links.is_empty());
    }

    #[test]
    fn every_provider_spelling_of_the_create_tool_reads() {
        let compact = json!({ "orbitTask": row() });
        for name in [
            "mcp__orbit__task-create",
            "orbit.task-create",
            " orbit:task_create ",
        ] {
            assert_eq!(
                orbit_task_create_row(name, &compact).and_then(|r| r["id"].as_i64()),
                Some(5753),
                "{name}"
            );
        }
    }

    #[test]
    fn the_result_unwraps_from_every_shape_the_wire_has() {
        let body = json!({ "data": row() });
        let text = body.to_string();
        let shapes = [
            body.clone(),
            Value::String(text.clone()),
            json!([{ "type": "text", "text": text }]),
            json!({ "structuredContent": body }),
            json!({ "orbitTask": row() }),
            json!({ "content": [{ "type": "text", "text": text }] }),
        ];
        for shape in shapes {
            let found = orbit_task_create_row("mcp__orbit__task-create", &shape)
                .unwrap_or_else(|| panic!("{shape}"));
            assert_eq!(found["title"], "Executor slice 4");
            assert_eq!(found["subtask_counts"]["total"], 3);
        }
    }

    #[test]
    fn only_task_create_makes_a_card() {
        let compact = json!({ "orbitTask": row() });
        for name in [
            "mcp__orbit__task-show",
            "mcp__orbit__task-list",
            "Create a task",
            "orbit",
            "",
        ] {
            assert!(orbit_task_create_row(name, &compact).is_none(), "{name:?}");
        }
    }

    #[test]
    fn a_failed_or_empty_result_makes_no_card() {
        let name = "mcp__orbit__task-create";
        let mut failed = json!({ "orbitTask": row() });
        failed["isError"] = json!(true);
        assert!(orbit_task_create_row(name, &failed).is_none());
        let compacted_failure = Value::Object(
            conn_contract::tool_output::compact_dynamic_tool_output(&failed).expect("compact"),
        );
        assert!(orbit_task_create_row(name, &compacted_failure).is_none());
        assert!(orbit_task_create_row(name, &json!("not json")).is_none());
        assert!(orbit_task_create_row(name, &json!({ "data": {} })).is_none());
        assert!(orbit_task_create_row(name, &json!({ "sentMessage": "hi" })).is_none());
    }

    #[test]
    fn text_that_merely_quotes_a_task_makes_no_card() {
        let quoted =
            json!({ "content": [{ "type": "text", "text": "Created {\"orbitTask\": 1}" }] });
        assert!(orbit_task_create_row("mcp__orbit__task-create", &quoted).is_none());
    }

    #[test]
    fn the_row_is_cut_to_the_card_fields() {
        let mut wide = row();
        wide["brief"] = json!("a long brief the card never shows");
        let found = orbit_task_create_row("orbit.task-create", &json!({ "data": wide }));
        assert_eq!(found, Some(row()));
    }
}
