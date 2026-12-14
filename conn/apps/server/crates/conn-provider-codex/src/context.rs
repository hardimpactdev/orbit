//! The T3 text a Codex turn carries in `additionalContext` when the thread has T3's MCP
//! server: `buildCodexAdditionalContext` (`CodexDeveloperInstructions.ts`) and
//! `buildRuntimeInstructions` (`runtimeInstructions.ts`). The fixed texts are generated from
//! the monorepo into [`crate::instructions`]; `tests` compares the built values with what the
//! TS functions return (`testdata/instructions.json`).

use conn_provider::DesktopAccess;
use serde_json::{Map, Value, json};

use crate::instructions::{
    BROWSER_TOOLS, DEVICE_TOOLS, ORCHESTRATION, PULL_REQUEST_LINKING, thread_instructions,
    visual_instructions,
};

/// Tool families available to this session when building the Codex turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolAvailability {
    pub desktop: DesktopAccess,
    pub device: bool,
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
    context.insert("conn_orchestration_01".into(), entry(ORCHESTRATION));
    context.insert(
        "conn_orchestration_02".into(),
        entry(&thread_instructions(tools.desktop)),
    );
    context.insert(
        "conn_orchestration_03".into(),
        entry(&visual_instructions(tools.desktop)),
    );
    context.insert(
        "conn_runtime".into(),
        entry(&runtime_instructions("Codex", model, effort)),
    );
    let tool_text = [
        (tools.desktop == DesktopAccess::WithBrowser).then_some(BROWSER_TOOLS),
        (tools.desktop != DesktopAccess::Unavailable && tools.device).then_some(DEVICE_TOOLS),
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

    /// The TS recordings include the preview bullet even when the browser is off.
    /// Only that exact suffix may differ from the recording in those cases.
    #[test]
    fn matches_the_ts_builder_except_for_unavailable_browser_guidance() {
        let samples: Vec<Value> =
            serde_json::from_str(include_str!("../testdata/instructions.json")).unwrap();
        assert!(!samples.is_empty());
        for sample in samples {
            let runtime = &sample["runtime"];
            let browser = sample["tools"]
                .as_bool()
                .unwrap_or(sample["tools"]["browser"] == true);
            let tools = ToolAvailability {
                desktop: if browser {
                    DesktopAccess::WithBrowser
                } else {
                    DesktopAccess::WithoutBrowser
                },
                device: sample["tools"]["device"] == true,
            };
            let built = additional_context(
                runtime["model"].as_str().unwrap(),
                runtime["reasoningEffort"].as_str(),
                tools,
            );
            let mut expected = sample["context"].clone();
            if !browser {
                let visuals = &mut expected["conn_orchestration_03"]["value"];
                let prefix = visuals
                    .as_str()
                    .unwrap()
                    .strip_suffix(crate::instructions::PREVIEW)
                    .unwrap()
                    .strip_suffix('\n')
                    .unwrap();
                *visuals = json!(prefix);
            }
            assert_eq!(built, expected, "case {runtime}");
        }
    }

    #[test]
    fn unavailable_desktop_also_suppresses_device_guidance() {
        let context = additional_context(
            "gpt-6-astra",
            None,
            ToolAvailability {
                desktop: DesktopAccess::Unavailable,
                device: true,
            },
        );
        assert!(context.get("conn_tools").is_none());
        let secrets = context["conn_orchestration_02"]["value"].as_str().unwrap();
        assert!(secrets.contains("ask your parent"));
        assert!(!secrets.contains("sudo -S"));
        let visuals = context["conn_orchestration_03"]["value"].as_str().unwrap();
        assert!(visuals.contains("Ask your parent to publish"));
        assert!(visuals.contains("html_preview"));
    }

    #[test]
    fn device_guidance_requires_the_capability_and_fits_the_tools_entry() {
        for device in [false, true] {
            let context = additional_context(
                "gpt-6-astra",
                None,
                ToolAvailability {
                    desktop: DesktopAccess::WithBrowser,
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
