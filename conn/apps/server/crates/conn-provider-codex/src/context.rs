//! The upstream text a Codex turn carries in `additionalContext` when the thread has upstream's MCP
//! server: `buildCodexAdditionalContext` (`CodexDeveloperInstructions.ts`) and
//! `buildRuntimeInstructions` (`runtimeInstructions.ts`). The texts in [`crate::instructions`]
//! are hand-owned. Tests keep the original TS samples and check each Conn change explicitly.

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
        "<runtime_info>In case you're asked: you are running in Conn through the {harness} harness{model_info}{effort_info}. No need to mention this otherwise. You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in Conn's files viewer. When citing or creating an Orbit document, paste its returned link verbatim so the user can open it in Conn's files viewer instead of pasting raw hub.orbit URLs.</runtime_info>\n\n{PULL_REQUEST_LINKING}"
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

    // Keep the original samples intact. Each edit must find its exact old text
    // once, and the complete result must match the provider, including whitespace.
    fn edit(entry: &mut Value, before: &str, after: &str) {
        let text = entry["value"].as_str().unwrap();
        assert_eq!(text.matches(before).count(), 1, "{before}");
        entry["value"] = json!(text.replacen(before, after, 1));
    }

    #[test]
    fn matches_the_frozen_samples_with_only_reviewed_conn_changes() {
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
            let delegation = &mut expected["conn_orchestration_01"];
            edit(
                delegation,
                "another provider's model, user-asked settings, a separate checkout",
                "another provider's model (native types too), user-asked settings, already-requested children beyond native slots, a separate checkout",
            );
            edit(
                delegation,
                " A native type on another provider's model counts too.",
                "",
            );
            edit(
                &mut expected["conn_orchestration_01"],
                "Don't poll it (`task_status`, `sleep`,",
                "Don't poll it (`task_status`, `conn_thread_wait`, `conn_thread_read`, `sleep`,",
            );
            edit(
                &mut expected["conn_orchestration_02"],
                "`conn_thread_read` it before you answer about it.",
                "`conn_thread_read` it before you answer about it, except your own running delegate: its completion wakes you.",
            );
            edit(
                &mut expected["conn_orchestration_02"],
                "No card or host fallback.",
                "No card or host fallback. For an existing thread, use the destination environment's `threadId`.",
            );
            edit(
                &mut expected["conn_orchestration_02"],
                "Asked only to schedule: `schedule_task` without running its prompt.",
                "Asked only to schedule: `schedule_task` without running its prompt.\n- Asked for a monitor, reminder or recurring check, other than watching a pull request: use Conn's `schedule_task`, not a provider-native schedule, cron or timer tool.",
            );
            edit(
                &mut expected["conn_orchestration_02"],
                "Try the name once before you call it absent.",
                "Try the name once before you call it absent.\n- To wait for a background command you started (tests, a build), call `conn_background_wait` with its session ID before you end your turn. Do not mark work you leave running, or PRs.",
            );
            edit(
                &mut expected["conn_orchestration_03"],
                "Never start a server for it.",
                "Never start a server for it. Use absolute paths to original, unresized local images within the limits of 10 MiB per image and 25 MiB per page after inlining.",
            );
            edit(
                &mut expected["conn_runtime"],
                "watch_pull_request (or mcp_conn_watch_pull_request)",
                "watch_pull_request",
            );
            if browser {
                edit(
                    &mut expected["conn_tools"],
                    " (and `submit: true` on `preview_act` type).",
                    ". Use `submit: true` on `preview_act` type only when you intend to press Enter.",
                );
            } else {
                edit(
                    &mut expected["conn_orchestration_03"],
                    "\n- Never use `preview_*` unasked to verify or show your own edit. Use them when the current request asks for browser work, including recording edits, or names a page or tab. For multi-step browsing, searching, filtering, or form flows, prefer `preview_run` first (pass `url` and known text in `inputs`); fall back to `preview_snapshot` (`compact: true`) and `preview_act` when inspecting specific elements or if `preview_run` is unconfigured. Don't repeat preview calls from an earlier turn. Public pages: web fetch or search unless browser work was asked; then preview tools only, no web fetch. Close a tab you opened before you reply, unless the user asked for it or uses it.",
                    "",
                );
            }
            if tools.device {
                // Conn's device tools are its own: the sample's section gives way to theirs whole.
                let value = expected["conn_tools"]["value"].as_str().unwrap();
                let at = value.find("## Conn devices").unwrap();
                let section = value[at..]
                    .split("\n\n## Conn browser")
                    .next()
                    .unwrap()
                    .to_owned();
                edit(
                    &mut expected["conn_tools"],
                    &section,
                    crate::instructions::DEVICE_TOOLS,
                );
            }
            assert_eq!(built, expected, "case {runtime}");
            for entry in built.as_object().unwrap().values() {
                assert!(entry["value"].as_str().unwrap().len() <= 4000);
            }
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
        assert!(visuals.contains("original, unresized local images"));
        for tool in [
            "preview_",
            "device_",
            "request_secret",
            "html_render",
            "conn_theme_",
        ] {
            assert!(!context.to_string().contains(tool), "{tool}");
        }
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

    /// Every Codex agent, a child too, learns to wait on its background command with
    /// `conn_background_wait` and the session ID Codex shows it, as Claude's text says.
    #[test]
    fn codex_agents_learn_to_wait_on_their_background_commands() {
        for desktop in [
            DesktopAccess::WithBrowser,
            DesktopAccess::WithoutBrowser,
            DesktopAccess::Unavailable,
        ] {
            let context = additional_context(
                "gpt-6-astra",
                None,
                ToolAvailability {
                    desktop,
                    device: false,
                },
            );
            let text = context["conn_orchestration_02"]["value"].as_str().unwrap();
            assert!(
                text.contains(
                    "call `conn_background_wait` with its session ID before you end your turn"
                ),
                "{desktop:?}: {text}"
            );
            assert!(text.contains("Do not mark work you leave running"));
            assert!(text.len() <= 4000);
        }
    }

    /// Every Codex agent, a child too, gets the monitor rule Claude gets.
    #[test]
    fn codex_agents_schedule_monitors_with_conn() {
        let rule = conn_provider::AGENT_INSTRUCTIONS
            .lines()
            .find(|line| line.starts_with("- Asked for a monitor"))
            .unwrap();
        assert!(rule.contains("`schedule_task`"));
        for desktop in [
            DesktopAccess::WithBrowser,
            DesktopAccess::WithoutBrowser,
            DesktopAccess::Unavailable,
        ] {
            let context = additional_context(
                "gpt-6-astra",
                None,
                ToolAvailability {
                    desktop,
                    device: false,
                },
            );
            let text = context["conn_orchestration_02"]["value"].as_str().unwrap();
            assert!(text.lines().any(|line| line == rule), "{desktop:?}: {text}");
            assert!(text.len() <= 4000);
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
