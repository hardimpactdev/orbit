//! The T3 text a Codex turn carries in `additionalContext` when the thread has T3's MCP
//! server: `buildCodexAdditionalContext` (`CodexDeveloperInstructions.ts`) and
//! `buildRuntimeInstructions` (`runtimeInstructions.ts`). The fixed texts are generated from
//! the monorepo into [`crate::instructions`]; `tests` compares the built values with what the
//! TS functions return (`testdata/instructions.json`).

use serde_json::{Map, Value, json};

use crate::instructions::{
    BROWSER_TOOLS, DEVICE_TOOLS, ORCHESTRATION_SECTIONS, PULL_REQUEST_LINKING,
};

/// `T3CodeToolAvailability`: which T3 tool families the thread can use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolAvailability {
    pub browser: bool,
    pub device: bool,
}

impl Default for ToolAvailability {
    /// What TS assumes without an MCP session's own answer: browser tools on, devices off.
    fn default() -> Self {
        Self {
            browser: true,
            device: false,
        }
    }
}

/// `toSingleLine`: runs of whitespace become one space; the ends are trimmed.
fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `buildRuntimeInstructions({ harness, model, reasoningEffort })` with the pull request
/// linking block.
pub fn runtime_instructions(harness: &str, model: &str, effort: Option<&str>) -> String {
    let harness = single_line(harness);
    let model = single_line(model);
    let effort = single_line(effort.unwrap_or(""));
    let model_info = if !model.is_empty() && model != "auto" && model != "default" {
        format!(", as {model}")
    } else {
        String::new()
    };
    let effort_info = if effort.is_empty() {
        String::new()
    } else {
        format!(" with {effort} reasoning effort")
    };
    format!(
        "<runtime_info>In case you're asked: you are running in Conn through the {harness} harness{model_info}{effort_info}. No need to mention this otherwise. You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in Conn's files viewer.</runtime_info>\n\n{PULL_REQUEST_LINKING}"
    )
}

/// `buildCodexAdditionalContext`: numbered orchestration sections, the runtime line, and the
/// tool texts for the available tools. Keys sort in the order Codex must emit them.
pub fn additional_context(model: &str, effort: Option<&str>, tools: ToolAvailability) -> Value {
    let entry = |value: &str| json!({ "kind": "application", "value": value });
    let mut context = Map::new();
    for (index, section) in ORCHESTRATION_SECTIONS.iter().enumerate() {
        context.insert(
            format!("conn_orchestration_{:02}", index + 1),
            entry(section),
        );
    }
    context.insert(
        "conn_runtime".into(),
        entry(&runtime_instructions("Codex", model, effort)),
    );
    let tool_text = [
        tools.browser.then_some(BROWSER_TOOLS),
        tools.device.then_some(DEVICE_TOOLS),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n");
    if !tool_text.is_empty() {
        context.insert("conn_tools".into(), entry(&tool_text));
    }
    Value::Object(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every case recorded through the TS function (`testdata/instructions.json`).
    #[test]
    fn matches_the_ts_builder_byte_for_byte() {
        let samples: Vec<Value> =
            serde_json::from_str(include_str!("../testdata/instructions.json")).unwrap();
        assert!(!samples.is_empty());
        for sample in samples {
            let runtime = &sample["runtime"];
            let tools = match &sample["tools"] {
                Value::Bool(b) => ToolAvailability {
                    browser: *b,
                    device: false,
                },
                t => ToolAvailability {
                    browser: t["browser"] == true,
                    device: t["device"] == true,
                },
            };
            let built = additional_context(
                runtime["model"].as_str().unwrap(),
                runtime["reasoningEffort"].as_str(),
                tools,
            );
            assert_eq!(built, sample["context"], "case {runtime}");
        }
    }

    #[test]
    fn device_guidance_requires_the_capability_and_fits_the_tools_entry() {
        for device in [false, true] {
            let context = additional_context(
                "gpt-6-astra",
                None,
                ToolAvailability {
                    browser: true,
                    device,
                },
            );
            let tools = &context["conn_tools"];
            assert_eq!(tools["kind"], "application");
            let text = tools["value"].as_str().unwrap();
            assert!(text.len() <= 4000);
            assert!(text.contains("preview_run"));
            for phrase in [
                "device_open",
                "`id` as `deviceId`",
                "stale",
                "two delivered inputs",
                "main thread",
            ] {
                assert_eq!(text.contains(phrase), device, "{phrase}");
            }
        }
    }

    /// The composed context sends agents to `conn_environment_links` and an `environmentId`,
    /// with the line Claude gets, and never to Orbit's session tools, which a model cannot call.
    #[test]
    fn context_targets_linked_environments_not_session_tools() {
        let context = additional_context("gpt-5.4", None, ToolAvailability::default());
        let built = context
            .as_object()
            .unwrap()
            .values()
            .filter_map(|entry| entry["value"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let line = conn_provider::AGENT_INSTRUCTIONS
            .lines()
            .find(|line| line.contains("`conn_environment_links`"))
            .unwrap();
        assert!(built.contains(line));
        assert!(built.contains("`target.environmentId` for `delegate_task`"));
        for stale in ["conn-environment-session", "conn-environment-list"] {
            assert!(!built.contains(stale), "{stale}");
        }
    }
}
