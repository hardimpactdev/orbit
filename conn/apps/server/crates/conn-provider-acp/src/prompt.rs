//! The text T3 sends with an ACP prompt: `t3AcpPromptWithInstructions` around the user's
//! message and the runtime notes of `buildRuntimeInstructions`, from the generated texts in
//! [`crate::instructions`].

use crate::instructions::{
    PROMPT_PREFIXES, PROMPT_SUFFIX, RUNTIME_AFTER_HARNESS, RUNTIME_AFTER_MODEL,
    RUNTIME_AFTER_MODEL_UNLINKED, RUNTIME_BEFORE_HARNESS,
};

/// `T3AcpInstructionState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InstructionState {
    pub plan_mode: bool,
    pub has_conn_mcp: bool,
    pub has_device_tools: bool,
}

/// `t3AcpPromptWithInstructions`.
pub(crate) fn wrap(
    prompt: &str,
    state: InstructionState,
    previous: Option<InstructionState>,
) -> String {
    if prompt.trim_start().starts_with('/') || previous == Some(state) {
        return prompt.to_owned();
    }
    // Device tools only count with the MCP server, as in the TS list.
    let device = state.has_conn_mcp && state.has_device_tools;
    let prefix = PROMPT_PREFIXES
        .iter()
        .find(|(plan, mcp, dev, _)| {
            *plan == state.plan_mode && *mcp == state.has_conn_mcp && *dev == device
        })
        .map_or("", |entry| entry.3);
    format!("{prefix}{prompt}{PROMPT_SUFFIX}")
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `buildRuntimeInstructions({ harness, model, pullRequestLinking })`.
pub(crate) fn runtime_instructions(harness: &str, model: &str, linking: bool) -> String {
    let harness = single_line(harness);
    let model = single_line(model);
    let model_info = if !model.is_empty() && model != "auto" && model != "default" {
        format!(", as {model}")
    } else {
        String::new()
    };
    let after = if linking {
        RUNTIME_AFTER_MODEL
    } else {
        RUNTIME_AFTER_MODEL_UNLINKED
    };
    format!("{RUNTIME_BEFORE_HARNESS}{harness}{RUNTIME_AFTER_HARNESS}{model_info}{after}")
}

/// A zero-width space: before a `/` it hides the slash command from `agy` and stays invisible.
const GUARD: char = '\u{200B}';

/// Hides slash commands in text that nobody typed to Antigravity. `agy` 1.6.4 runs a command
/// anywhere in a prompt, so a delegated result that only mentions `/goal` would start a goal.
///
/// As `agy` does, it takes a `/name` between white space, or the text's ends, for a command.
/// `agy` also looks inside code. There only `/goal`, which would change how the turn ends, is
/// hidden, so that a quoted shell command keeps its paths intact.
pub(crate) fn neutralize_slash_tokens(text: &str) -> String {
    let mut code = code_ranges(text).into_iter().peekable();
    let mut out = String::with_capacity(text.len() + 16);
    let mut starts_word = true;
    for (at, c) in text.char_indices() {
        if c == '/' && starts_word {
            while code.next_if(|range| range.end <= at).is_some() {}
            let in_code = code.peek().is_some_and(|range| range.contains(&at));
            let rest = text.get(at + 1..).unwrap_or_default();
            let name = rest.split(char::is_whitespace).next().unwrap_or_default();
            let command = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'));
            if command && (!in_code || name == "goal") {
                out.push(GUARD);
            }
        }
        out.push(c);
        starts_word = c.is_whitespace();
    }
    out
}

/// Undoes [`neutralize_slash_tokens`] in text the agent quoted.
pub(crate) fn restore_slash_tokens(text: &str) -> String {
    text.replace("\u{200B}/", "/")
}

/// The code spans and fences of `text`: from a run of backticks to the next run as long.
fn code_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (at, _) in text.match_indices('`') {
        match runs.last_mut() {
            Some((start, len)) if *start + *len == at => *len += 1,
            _ => runs.push((at, 1)),
        }
    }
    // The last run of each length: a run at or after it has no partner, without a search.
    let last: std::collections::HashMap<usize, usize> = runs
        .iter()
        .enumerate()
        .map(|(n, (_, len))| (*len, n))
        .collect();
    let mut ranges = Vec::new();
    let mut open = 0;
    while let Some(&(start, len)) = runs.get(open) {
        if last.get(&len).is_some_and(|n| *n > open)
            && let Some((n, (end, _))) = runs
                .iter()
                .enumerate()
                .skip(open + 1)
                .find(|(_, (_, other))| *other == len)
        {
            ranges.push(start..end + len);
            open = n;
        }
        open += 1;
    }
    ranges
}

/// A message's text as `agy` gets it: only the sender's own words can hold a slash command.
pub(crate) fn antigravity_text(message: &conn_provider::TurnMessage) -> String {
    let (before, own, after) = message.parts();
    [
        neutralize_slash_tokens(before).as_str(),
        own,
        neutralize_slash_tokens(after).as_str(),
    ]
    .concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn samples() -> Value {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/instructions.json");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn state(value: &Value) -> InstructionState {
        InstructionState {
            plan_mode: value["interactionMode"] == "plan",
            has_conn_mcp: value["hasT3Mcp"] == true,
            has_device_tools: value["hasDeviceTools"] == true,
        }
    }

    #[test]
    fn matches_the_ts_functions() {
        let samples = samples();
        for case in samples["prompts"].as_array().unwrap() {
            let previous = case.get("previousState").map(state);
            assert_eq!(
                wrap(
                    case["prompt"].as_str().unwrap(),
                    state(&case["state"]),
                    previous
                ),
                // The recording has the fallback's variables under T3's names.
                case["text"]
                    .as_str()
                    .unwrap()
                    .replace("T3_ACP_MCP_", "CONN_ACP_MCP_"),
                "prompt {case}"
            );
        }
        for case in samples["runtime"].as_array().unwrap() {
            assert_eq!(
                runtime_instructions(
                    case["harness"].as_str().unwrap(),
                    case["model"].as_str().unwrap(),
                    case["pullRequestLinking"] != false
                ),
                case["text"].as_str().unwrap(),
                "runtime {}",
                case["model"]
            );
        }
    }

    /// Every prompt that carries the orchestration text sends agents to
    /// `conn_environment_links` and an `environmentId`, with the line Claude gets, and never to
    /// Orbit's session tools, which a model cannot call.
    #[test]
    fn prompts_target_linked_environments_not_session_tools() {
        let line = conn_provider::AGENT_INSTRUCTIONS
            .lines()
            .find(|line| line.contains("`conn_environment_links`"))
            .unwrap();
        let mut carried = 0;
        for plan_mode in [false, true] {
            for has_device_tools in [false, true] {
                let state = InstructionState {
                    plan_mode,
                    has_conn_mcp: true,
                    has_device_tools,
                };
                let text = wrap("hi", state, None);
                assert!(text.contains(line), "{state:?}");
                for stale in ["conn-environment-session", "conn-environment-list"] {
                    assert!(!text.contains(stale), "{stale} {state:?}");
                }
                carried += 1;
            }
        }
        assert_eq!(carried, 4);
    }

    /// What `agy` 1.6.4 does with each text (its `[Slash Command]` note in the transcript).
    #[test]
    fn slash_commands_agy_would_run_are_hidden_and_nothing_else_changes() {
        for (text, hidden) in [
            ("the /goal here", "the \u{200B}/goal here"),
            ("a\n/goal b", "a\n\u{200B}/goal b"),
            ("/plan it", "\u{200B}/plan it"),
            ("x\u{a0}/goal b", "x\u{a0}\u{200B}/goal b"),
            ("run /plugin:do_it-now", "run \u{200B}/plugin:do_it-now"),
            ("`a` /goal `b`", "`a` \u{200B}/goal `b`"),
            ("`unclosed /plan", "`unclosed \u{200B}/plan"),
            ("``a ` b`` /plan", "``a ` b`` \u{200B}/plan"),
            // `agy` starts a goal from inside code too.
            ("`run /goal now`", "`run \u{200B}/goal now`"),
            ("```\n/goal\n```", "```\n\u{200B}/goal\n```"),
        ] {
            assert_eq!(neutralize_slash_tokens(text), hidden);
            assert_eq!(neutralize_slash_tokens(hidden), hidden, "twice");
            assert_eq!(restore_slash_tokens(hidden), text);
        }
        for text in [
            "`/goal`",
            "``/goal``",
            "`ls /tmp`",
            "```\ncd /srv && ls\n```",
            "src/goal/x",
            "see /tmp/plan and /goal/x",
            "https://x.y/goal",
            "(/goal)",
            "a / b",
            "/",
            "",
        ] {
            assert_eq!(neutralize_slash_tokens(text), text);
        }
    }

    /// Conn's own instructions go out as they are, so they must hold no slash command.
    #[test]
    fn the_instructions_hold_no_slash_command() {
        for (_, _, _, prefix) in PROMPT_PREFIXES {
            assert_eq!(neutralize_slash_tokens(prefix), *prefix);
        }
        for text in [
            PROMPT_SUFFIX.to_owned(),
            runtime_instructions("Antigravity", "gemini", true),
            runtime_instructions("Antigravity", "gemini", false),
        ] {
            assert_eq!(neutralize_slash_tokens(&text), text);
        }
    }

    #[test]
    fn only_the_senders_own_words_keep_their_slash_commands() {
        use conn_contract::OrchestrationV2CreationSource as Source;
        let mut message = conn_provider::TurnMessage::user(
            "m1".into(),
            "Earlier: /goal a\n\nUser message:\n/goal b\n\n<t3_context>/goal c </t3_context> /goal d"
                .into(),
            vec![],
        );
        message.injected = conn_provider::InjectedText {
            before: "Earlier: /goal a\n\nUser message:\n".len(),
            after: "\n\n<t3_context>/goal c </t3_context> /goal d".len(),
        };
        assert_eq!(
            antigravity_text(&message),
            "Earlier: \u{200B}/goal a\n\nUser message:\n/goal b\n\n<t3_context>/goal c </t3_context> \u{200B}/goal d"
        );
        message.injected = Default::default();
        message.text = "/goal b and /goal c".into();
        assert_eq!(antigravity_text(&message), message.text);
        // Conn Server wrote all of it, whoever caused it.
        message.creation_source = Source::Server;
        assert_eq!(
            antigravity_text(&message),
            "\u{200B}/goal b and \u{200B}/goal c"
        );
        // Lengths that do not fit the text hide nothing and do not panic.
        message.creation_source = Source::Web;
        message.injected = conn_provider::InjectedText {
            before: 9999,
            after: 1,
        };
        assert_eq!(antigravity_text(&message), message.text);
    }
}
