//! Read prompt markers and jump windows from the same visible rows as the timeline.
//! Both consume the compact covering index. Only the jump materializes message bodies.
use crate::transcript::RowSink;
use conn_contract::ThreadOutlineMarker;
use serde_json::Value;
use std::collections::HashSet;

pub(crate) const ROWS: &str = "SELECT descriptor FROM history_rows INDEXED BY history_outline_rows
    WHERE thread_id=?1 AND kind='turnItems' ORDER BY ordinal,id";

pub(crate) struct Markers {
    pub(crate) markers: Vec<ThreadOutlineMarker>,
    previous_human: bool,
    checkpoint_runs: HashSet<String>,
}

impl Markers {
    pub(crate) fn new(checkpoint_runs: HashSet<String>) -> Self {
        Self {
            markers: Vec::new(),
            previous_human: false,
            checkpoint_runs,
        }
    }
}

impl RowSink for Markers {
    const ITEMS_SQL: &'static str = ROWS;

    fn has_room(&self, _: u64) -> bool {
        true
    }

    fn push(
        &mut self,
        visibility: &str,
        _: Value,
        _: Value,
        item: Value,
        _: Option<usize>,
    ) -> Result<bool, String> {
        let kind = item["type"].as_str().unwrap_or_default();
        let status = item["status"].as_str().unwrap_or_default();
        if kind == "checkpoint"
            || item["hiddenPreparation"] == 1
            || (kind == "user_message"
                && item["inputIntent"] == "queued_turn"
                && status == "cancelled")
        {
            return Ok(true);
        }
        let queued =
            kind == "user_message" && item["inputIntent"] == "queued_turn" && status == "pending";
        let prompt = kind == "user_message" && !queued;
        let human = prompt && item["createdBy"] == "user";
        let text = item["text"].as_str().unwrap_or_default();
        if prompt && !(human && self.previous_human) {
            let preview = text
                .lines()
                .map(str::trim)
                .find(|s| !s.is_empty())
                .unwrap_or("Message");
            self.markers.push(ThreadOutlineMarker {
                entry_id: item["id"].as_str().ok_or("prompt missing id")?.to_owned(),
                preview: truncate(preview, 96),
                assistant_preview: None,
                is_agent_prompt: !human,
                has_checkpoint: false,
                has_error: false,
            });
        } else if !prompt
            && !queued
            && let Some(marker) = self.markers.last_mut()
        {
            if kind == "assistant_message" {
                let clean = text
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with("```"))
                    .map(|s| {
                        s.trim_start_matches('#')
                            .trim_start_matches('-')
                            .trim_start_matches('*')
                            .trim()
                            .replace("**", "")
                            .replace('`', "")
                    })
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                if !clean.is_empty() {
                    marker.assistant_preview = Some(truncate(&clean, 160));
                }
            }
            let failed = matches!(status, "failed" | "cancelled" | "interrupted");
            marker.has_error |= match kind {
                "error" => true,
                "subagent" => status == "failed",
                "command_execution" => {
                    failed || (status == "completed" && item["commandFailed"] == 1)
                }
                "file_change" | "file_search" | "web_search" | "dynamic_tool" | "todo_list"
                | "approval_request" | "link_request" | "thread_created" => failed,
                _ => false,
            };
            marker.has_checkpoint |= visibility == "local"
                && item["runId"]
                    .as_str()
                    .is_some_and(|run| self.checkpoint_runs.contains(run));
        }
        self.previous_human = human;
        Ok(true)
    }
}

fn truncate(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prompt_groups_skip_hidden_items_but_keep_distinct_agent_prompts() {
        let mut result = Markers::new(["r".to_owned()].into());
        for item in [
            json!({"type":"user_message","id":"first","createdBy":"user","text":"  😊 first\nsecond"}),
            json!({"type":"checkpoint"}),
            json!({"type":"user_message","id":"second","createdBy":"user"}),
            json!({"type":"assistant_message","text":"# Done **well**","runId":"r"}),
            json!({"type":"command_execution","commandFailed":1,"status":"completed"}),
            json!({"type":"user_message","id":"agent","createdBy":"agent"}),
            json!({"type":"user_message","id":"queued","inputIntent":"queued_turn","status":"pending"}),
            json!({"type":"user_message","id":"last","createdBy":"user"}),
        ] {
            result
                .push("local", json!("t"), item["id"].clone(), item, None)
                .unwrap();
        }
        let markers = result.markers;
        assert_eq!(
            markers
                .iter()
                .map(|m| m.entry_id.as_str())
                .collect::<Vec<_>>(),
            ["first", "agent", "last"]
        );
        assert_eq!(markers[0].preview, "😊 first");
        assert_eq!(markers[0].assistant_preview.as_deref(), Some("Done well"));
        assert!(markers[0].has_checkpoint && markers[0].has_error);
        assert!(markers[1].is_agent_prompt);
    }
}
