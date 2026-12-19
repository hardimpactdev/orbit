//! Presentation data which the plain transcript does not carry.
use conn_contract::{OrchestrationV2TurnItemDynamicTool, OrchestrationV2TurnItemUserMessage};
use serde_json::Value;

mod delegation;
pub use delegation::{DelegatedResult, cached_completion_id, completion_results};

#[derive(Clone, Debug, PartialEq)]
pub enum FeedDetail {
    Delegated(Vec<DelegatedResult>),
    DelegatedNotice {
        run: Option<String>,
        tasks: Vec<String>,
    },
    Message {
        sender: Option<String>,
        thread: Option<String>,
        environment: Option<String>,
        reviews: Vec<ReviewExcerpt>,
    },
    Html {
        attachment: String,
        title: String,
        height: u32,
    },
    Mcp {
        thread: String,
        attachment: String,
        title: String,
    },
    Task(Value),
    /// A brief an agent proposed with `propose_orbit_task_brief`. No Hub task exists for it: it is never a
    /// [`FeedDetail::Task`], and it carries no task id or link.
    BriefProposal(Box<conn_contract::brief_proposal::OrbitTaskBriefProposal>),
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewExcerpt {
    pub context_id: String,
    pub file_path: String,
    pub range_label: String,
    pub text: String,
    pub diff: String,
}

pub(crate) fn message_detail(item: &OrchestrationV2TurnItemUserMessage) -> Option<FeedDetail> {
    if item.created_by == conn_contract::OrchestrationV2Actor::Agent
        && item.creation_source == conn_contract::OrchestrationV2CreationSource::Server
        && let Some(results) = completion_results(&item.text)
    {
        return Some(FeedDetail::Delegated(results));
    }
    let reviews: Vec<_> = item
        .context
        .iter()
        .flat_map(|c| &c.records)
        .filter(|r| r["kind"] == "review-comment")
        .filter_map(|r| serde_json::from_value(r.clone()).ok())
        .collect();
    let linked = item.linked_sender.as_ref();
    (linked.is_some() || item.sender_thread_id.is_some() || !reviews.is_empty()).then(|| {
        FeedDetail::Message {
            sender: linked.map(|s| s.title.clone()),
            thread: linked
                .map(|s| s.thread_id.clone())
                .or_else(|| item.sender_thread_id.clone()),
            environment: linked.map(|s| s.environment_id.clone()),
            reviews,
        }
    })
}

pub(crate) fn tool_detail(item: &OrchestrationV2TurnItemDynamicTool) -> Option<FeedDetail> {
    let name = item.tool_name.as_deref()?;
    let output = item.output.as_ref()?.as_ref()?;
    if crate::orbit_task::is_brief_proposal_tool(name) {
        return crate::orbit_task::orbit_task_brief_proposal(name, output)
            .map(|proposal| FeedDetail::BriefProposal(Box::new(proposal)));
    }
    read_receipt(&item.thread_id, name, output, 0)
}

fn read_receipt(thread: &str, name: &str, output: &Value, depth: u8) -> Option<FeedDetail> {
    if depth > 5
        || output["_tag"] == "OrchestratorMcpFailure"
        || output["isError"] == true
        || output["is_error"] == true
        || !output["error"].is_null()
    {
        return None;
    }
    if let Some(text) = output.as_str() {
        if text.len() > 65536 {
            return None;
        }
        return read_receipt(thread, name, &serde_json::from_str(text).ok()?, depth + 1);
    }
    if let Some(nested) = output
        .get("structuredContent")
        .or_else(|| output.get("content"))
    {
        return read_receipt(thread, name, nested, depth + 1);
    }
    if let Some(blocks) = output.as_array() {
        return blocks
            .iter()
            .take(16)
            .find_map(|b| read_receipt(thread, name, b.get("text")?, depth + 1));
    }
    if let Some(app) = output.get("t3McpApp") {
        let server = app["server"].as_str()?;
        let tool = app["tool"].as_str()?;
        if (name == format!("{server}.{tool}") || name == format!("mcp__{server}__{tool}"))
            && app["resourceUri"].as_str()?.starts_with("ui://")
        {
            return Some(FeedDetail::Mcp {
                thread: thread.to_owned(),
                attachment: asset_id(app)?,
                title: format!("{server} · {tool}"),
            });
        }
    }
    if matches!(
        name,
        "html_render"
            | "conn.html_render"
            | "t3-code.html_render"
            | "mcp__conn__html_render"
            | "mcp__t3-code__html_render"
            | "execute"
    ) {
        let html = output.get("htmlRender")?;
        return Some(FeedDetail::Html {
            attachment: asset_id(html)?,
            title: html["title"].as_str()?.to_owned(),
            height: html["height"].as_u64()?.clamp(80, 2000) as u32,
        });
    }
    let name = name
        .to_ascii_lowercase()
        .replace("mcp__", "")
        .replace("__", ".")
        .replace(['/', ':', ' '], ".")
        .replace('_', "-");
    if name == "orbit.task-create" {
        let row = output.get("orbitTask").or_else(|| output.get("data"))?;
        // Hub `task:create` returns `subtasks` without counts: derive them before the cut drops
        // `subtasks`.
        let row = conn_contract::tool_output::with_subtask_counts(row);
        row.get("id")?.as_i64()?;
        row.get("title")?.as_str()?;
        let mut card = serde_json::Map::new();
        for key in [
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
        ] {
            if let Some(v) = row.get(key) {
                card.insert(key.to_owned(), v.clone());
            }
        }
        return Some(FeedDetail::Task(Value::Object(card)));
    }
    None
}

fn asset_id(value: &Value) -> Option<String> {
    value["attachmentId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .map(str::to_owned)
}

pub(crate) fn notification_detail(
    item: &conn_contract::OrchestrationV2TurnItemNotification,
) -> Option<FeedDetail> {
    use conn_contract::{
        OrchestrationV2NotificationSource as Source,
        OrchestrationV2NotificationSourceMonitorPullRequestSectionOutcome as Outcome,
    };
    let Source::DelegatedTask(source) = &item.source else {
        return None;
    };
    if item.outcome == Outcome::Updated {
        return None;
    }
    if let Some(detail) = item.detail.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Some(results) = completion_results(detail) {
            return Some(FeedDetail::Delegated(results));
        }
        let task = source
            .task_ids
            .first()
            .cloned()
            .unwrap_or_else(|| item.id.clone());
        let title =
            crate::conn_tools::humanize_delegated_task_ids(&item.summary, &|_| None).into_owned();
        let state = match item.outcome {
            Outcome::Failed => "Failed",
            Outcome::Cancelled => "Cancelled",
            Outcome::Completed => "Completed",
            _ => "Finished",
        };
        return Some(FeedDetail::Delegated(vec![DelegatedResult {
            task,
            title: Some(title),
            state: state.to_owned(),
            body: detail.to_owned(),
        }]));
    }
    Some(FeedDetail::DelegatedNotice {
        run: item.run_id.clone(),
        tasks: source.task_ids.clone(),
    })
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

    fn task_card(output: &Value) -> Option<Value> {
        match read_receipt("thread", "mcp__orbit__task-create", output, 0)? {
            FeedDetail::Task(card) => Some(card),
            _ => None,
        }
    }

    #[test]
    fn hub_task_create_receipts_derive_counts_before_the_cut() {
        for (subtasks, expected) in [(json!([]), ZERO_COUNTS), (mixed_subtasks(), MIXED_COUNTS)] {
            let body = json!({ "data": hub_row(subtasks) });
            let compacted = Value::Object(
                conn_contract::tool_output::compact_dynamic_tool_output(&body).expect("compact"),
            );
            for shape in [
                body.clone(),
                json!(body.to_string()),
                json!({ "content": [{ "type": "text", "text": body.to_string() }] }),
                compacted,
            ] {
                let card = task_card(&shape).unwrap_or_else(|| panic!("{shape}"));
                assert_eq!(card["subtask_counts"], counts(expected), "{shape}");
                assert!(card.get("subtasks").is_none() && card.get("brief").is_none());
            }
        }
    }

    #[test]
    fn hub_receipts_keep_explicit_counts_and_reject_failures_and_quotes() {
        let mut explicit = hub_row(mixed_subtasks());
        explicit["subtask_counts"] = json!({ "total": 9 });
        let card = task_card(&json!({ "data": explicit })).expect("card");
        assert_eq!(card["subtask_counts"], json!({ "total": 9 }));

        let body = json!({ "data": hub_row(mixed_subtasks()) });
        let mut failed = body.clone();
        failed["isError"] = json!(true);
        assert!(task_card(&failed).is_none());
        let compacted_failure = Value::Object(
            conn_contract::tool_output::compact_dynamic_tool_output(&failed).expect("compact"),
        );
        assert!(task_card(&compacted_failure).is_none());
        assert!(task_card(&json!({ "isError": true, "structuredContent": body })).is_none());
        assert!(task_card(&json!({ "error": "boom", "data": body["data"].clone() })).is_none());
        let quoted = json!({ "content": [{ "type": "text", "text": format!("Created {body}") }] });
        assert!(task_card(&quoted).is_none());
        assert!(read_receipt("thread", "mcp__orbit__task-show", &body, 0).is_none());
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

    fn tool_item(name: &str, output: Value) -> OrchestrationV2TurnItemDynamicTool {
        conn_contract::from_json(json!({
            "id": "tool-1", "threadId": "thread", "type": "dynamic_tool", "toolName": name,
            "status": "completed", "input": {}, "output": output, "ordinal": 1,
            "runId": null, "nodeId": null, "providerThreadId": null, "providerTurnId": null,
            "nativeItemRef": null, "parentItemId": null, "title": null, "startedAt": null,
            "completedAt": null, "updatedAt": "2026-12-19T00:00:00Z"
        }))
        .expect("dynamic tool item")
    }

    #[test]
    fn brief_proposal_feed_detail_is_never_a_task() {
        let body = brief_proposal_body(1, 10);
        let compacted = Value::Object(
            conn_contract::tool_output::compact_dynamic_tool_output(&body).expect("compact"),
        );
        for output in [
            body.clone(),
            compacted,
            json!({"content": [{"type": "text", "text": body.to_string()}]}),
        ] {
            match tool_detail(&tool_item(
                "mcp__conn__propose_orbit_task_brief",
                output.clone(),
            )) {
                Some(FeedDetail::BriefProposal(proposal)) => {
                    assert_eq!(proposal.to_value(), body["orbitTaskBriefProposal"]);
                    assert!(!proposal.readiness.ready);
                    assert_eq!(proposal.readiness.issues[0].code, "tasks.one_subtask");
                }
                other => panic!("{other:?}"),
            }
            // The same output under the task-create name makes no task card.
            assert!(tool_detail(&tool_item("mcp__orbit__task-create", output)).is_none());
        }
        let mut failed = body.clone();
        failed["isError"] = json!(true);
        assert!(tool_detail(&tool_item("mcp__conn__propose_orbit_task_brief", failed)).is_none());
        let quoted = json!({"content": [{"type": "text", "text": format!("Proposed {body}")}]});
        assert!(tool_detail(&tool_item("mcp__conn__propose_orbit_task_brief", quoted)).is_none());
        // A task-create receipt keeps its 5A card.
        let receipt = json!({ "data": hub_row(json!([])) });
        assert!(matches!(
            tool_detail(&tool_item("mcp__orbit__task-create", receipt)),
            Some(FeedDetail::Task(card)) if card["subtask_counts"] == counts(ZERO_COUNTS)
        ));
    }

    #[test]
    fn embedded_cards_require_matching_tool_and_asset() {
        let app = json!({"t3McpApp":{"attachmentId":"stored","server":"orbit","tool":"queue","resourceUri":"ui://queue"}});
        assert!(matches!(
            read_receipt("source-thread", "orbit.queue", &app, 0),
            Some(FeedDetail::Mcp { thread, .. }) if thread == "source-thread"
        ));
        assert!(read_receipt("source-thread", "other.queue", &app, 0).is_none());
        assert!(
            read_receipt(
                "source-thread",
                "orbit.queue",
                &json!({"isError":true,"structuredContent":app}),
                0
            )
            .is_none()
        );
        let html = json!({"htmlRender":{"attachmentId":"stored","title":"Summary","height":5000}});
        assert!(matches!(
            read_receipt(
                "source-thread",
                "mcp__conn__html_render",
                &json!({"content":[{"text":html.to_string()}]}),
                0
            ),
            Some(FeedDetail::Html { height: 2000, .. })
        ));
        assert!(read_receipt("source-thread", "random", &html, 0).is_none());
    }
}
