//! The text upstream sends with an ACP prompt: its instruction blocks around the user's
//! message and the runtime notes of `buildRuntimeInstructions`, from the generated texts in
//! [`crate::instructions`].

use crate::instructions::{
    PROMPT_PREFIXES, PROMPT_SUFFIX, RUNTIME_AFTER_HARNESS, RUNTIME_AFTER_MODEL,
    RUNTIME_AFTER_MODEL_UNLINKED, RUNTIME_BEFORE_HARNESS,
};

/// What the instruction blocks of a prompt depend on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InstructionState {
    pub plan_mode: bool,
    pub has_conn_mcp: bool,
    pub has_device_tools: bool,
}

/// The prompt with its instruction blocks, unless the agent already has them.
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
/// Code spans and fences stay as they are, so quoted commands and paths can be copied, although
/// `agy` looks for a command inside them too.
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
                && !name.ends_with(':')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'));
            if command && !in_code {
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

/// Whether a code fence can close after `prefix` on its line: indented, quoted (`>`), or in the
/// numbered lines of a terminal chip (`12 | `).
fn closes_fence_after(prefix: &str) -> bool {
    prefix
        .chars()
        .all(|c| c.is_whitespace() || c.is_ascii_digit() || matches!(c, '>' | '|'))
}

/// A character of the quote, list and line-number marks a line can begin with.
fn is_line_mark(c: char) -> bool {
    c.is_whitespace() || c.is_ascii_digit() || matches!(c, '>' | '|' | '-' | '*' | '+' | '.' | ')')
}

/// Whether one can open there: also in a list item, or after a label such as `comment: `.
fn opens_fence_after(prefix: &str) -> bool {
    prefix.trim_end().ends_with(':') || prefix.chars().all(is_line_mark)
}

/// The code spans and fences of `text`, as Markdown pairs them: a fence ends at a line of at
/// least as many backticks in the same quote, a span at the next run as long in the same
/// paragraph. An opener without a partner starts no code.
fn code_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    struct Run {
        start: usize,
        len: usize,
        opens_fence: bool,
        closes_fence: bool,
        /// The innermost quote (or numbered block) of its line; 0 outside any.
        quote: usize,
    }
    let mut runs: Vec<Run> = Vec::new();
    let mut blank_lines = Vec::new();
    // The quotes the current line is in, outermost first. A quote keeps its number until a
    // line without its mark.
    let mut quotes: Vec<(char, usize)> = Vec::new();
    let mut next_quote = 1;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        if line.trim().is_empty() {
            blank_lines.push(line_start);
        }
        let mut depth = 0;
        for mark in line
            .chars()
            .take_while(|c| is_line_mark(*c))
            .filter(|c| matches!(c, '>' | '|'))
        {
            if quotes.get(depth).is_none_or(|(open, _)| *open != mark) {
                quotes.truncate(depth);
                quotes.push((mark, next_quote));
                next_quote += 1;
            }
            depth += 1;
        }
        quotes.truncate(depth);
        let quote = quotes.last().map_or(0, |(_, id)| *id);
        let first = runs.len();
        for (at, _) in line.match_indices('`') {
            match runs.get_mut(first..).and_then(<[Run]>::last_mut) {
                Some(run) if run.start + run.len == line_start + at => run.len += 1,
                _ => runs.push(Run {
                    start: line_start + at,
                    len: 1,
                    opens_fence: false,
                    closes_fence: false,
                    quote,
                }),
            }
        }
        // Only a line's last run can be a fence: no backtick may follow it.
        if let Some(run) = runs.get_mut(first..).and_then(<[Run]>::last_mut)
            && run.len >= 3
        {
            let at = run.start - line_start;
            let prefix = line.get(..at).unwrap_or_default();
            let rest = line.get(at + run.len..).unwrap_or_default();
            run.opens_fence = opens_fence_after(prefix);
            run.closes_fence = closes_fence_after(prefix) && rest.trim().is_empty();
        }
        line_start += line.len();
    }
    // Where each fence would end, from the last run back. Of the ends still ahead in a quote,
    // the nearest is on top; one hides those behind it that are no longer.
    let mut fence_ends = vec![None; runs.len()];
    let mut ahead: std::collections::HashMap<usize, Vec<(usize, usize)>> = Default::default();
    for (n, run) in runs.iter().enumerate().rev() {
        let ends = ahead.entry(run.quote).or_default();
        if run.opens_fence
            && let Some(end) = fence_ends.get_mut(n)
        {
            *end = ends
                .iter()
                .rfind(|(len, _)| *len >= run.len)
                .map(|(_, at)| *at);
        }
        if run.closes_fence {
            while ends.pop_if(|(len, _)| *len <= run.len).is_some() {}
            ends.push((run.len, n));
        }
    }
    let mut ranges = Vec::new();
    let mut open = 0;
    while let Some(run) = runs.get(open) {
        let close = if run.opens_fence {
            fence_ends.get(open).copied().flatten()
        } else {
            let paragraph = blank_lines
                .get(blank_lines.partition_point(|blank| *blank <= run.start))
                .copied()
                .unwrap_or(text.len());
            runs.iter()
                .enumerate()
                .skip(open + 1)
                .take_while(|(_, r)| r.start < paragraph)
                .find(|(_, r)| r.len == run.len)
                .map(|(n, _)| n)
        };
        if let Some((n, end)) = close.and_then(|n| Some((n, runs.get(n)?))) {
            ranges.push(run.start..end.start + end.len);
            open = n;
        }
        open += 1;
    }
    ranges
}

/// A message's text as `agy` gets it: only what the sender typed can hold a slash command.
pub(crate) fn antigravity_text(message: &conn_provider::TurnMessage) -> String {
    let (before, own, after) = message.parts();
    let mut out = neutralize_slash_tokens(before);
    let mut typed_from = 0;
    for label in &message.injected.labels {
        if let (Some(typed), Some(text)) =
            (own.get(typed_from..label.start), own.get(label.clone()))
        {
            out.push_str(typed);
            out.push_str(&neutralize_slash_tokens(text));
            typed_from = label.end;
        }
    }
    out.push_str(own.get(typed_from..).unwrap_or_default());
    out.push_str(&neutralize_slash_tokens(after));
    out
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
                // The fallback's variables, under the current prefix.
                crate::replay_tests::with_prefix(
                    case["text"].as_str().unwrap(),
                    "CONN",
                    "_ACP_MCP_"
                ),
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

    /// Every prompt with the Conn server carries the monitor rule Claude gets, and the delegate
    /// polling rule beside it. A prompt without the server names no tool it cannot call.
    #[test]
    fn prompts_schedule_monitors_with_conn_only_when_it_is_there() {
        let line = |start: &str| {
            conn_provider::AGENT_INSTRUCTIONS
                .lines()
                .find(|line| line.starts_with(start))
                .unwrap()
        };
        let rule = line("- Asked for a monitor");
        assert!(rule.contains("`schedule_task`"));
        let polling = line("- Follow a running delegate's `next`.");
        let mut with_conn = 0;
        let mut without_conn = 0;
        for (_, has_conn_mcp, _, prefix) in PROMPT_PREFIXES {
            if *has_conn_mcp {
                assert!(prefix.lines().any(|line| line == rule), "{prefix}");
                assert!(prefix.lines().any(|line| line == polling), "{prefix}");
                with_conn += 1;
            } else {
                assert!(!prefix.contains("Asked for a monitor"), "{prefix}");
                assert!(!prefix.contains("schedule_task"), "{prefix}");
                without_conn += 1;
            }
        }
        assert_eq!((with_conn, without_conn), (4, 2));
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
            // Prose next to code.
            (
                "Use /goal: `run /goal now` or /goal it",
                "Use /goal: `run /goal now` or \u{200B}/goal it",
            ),
            (
                "/goal a\n```sh\n/goal b\n\ncd /srv\n```\n/goal c",
                "\u{200B}/goal a\n```sh\n/goal b\n\ncd /srv\n```\n\u{200B}/goal c",
            ),
            // Fences in a list, in a quote and after a label, each with a blank line inside.
            (
                "- ```sh\n  /plan a\n\n  b\n  ```\n- Use /goal next\n- ```\n  c\n  ```",
                "- ```sh\n  /plan a\n\n  b\n  ```\n- Use \u{200B}/goal next\n- ```\n  c\n  ```",
            ),
            (
                "> ```\n> /plan a\n>\n> ```\n> /goal b\n> ```\n> c\n> ```",
                "> ```\n> /plan a\n>\n> ```\n> \u{200B}/goal b\n> ```\n> c\n> ```",
            ),
            // A quoted fence is text inside a plain one, and a plain one inside a quoted one.
            (
                "```\n> ```\n> /plan a\n> ```\n/plan b\n```\n/goal c\n```\nd\n```",
                "```\n> ```\n> /plan a\n> ```\n/plan b\n```\n\u{200B}/goal c\n```\nd\n```",
            ),
            (
                "> ```\n> > ```\n> /plan a\n> ```\n> /goal b\n> ```\n> c\n> ```",
                "> ```\n> > ```\n> /plan a\n> ```\n> \u{200B}/goal b\n> ```\n> c\n> ```",
            ),
            // An open fence ends with its quote and does not reach the next one.
            (
                "> ```sh\n> cut off\n\n/goal a\n\n> ```sh\n> /plan b\n> ```",
                "> ```sh\n> cut off\n\n\u{200B}/goal a\n\n> ```sh\n> /plan b\n> ```",
            ),
            (
                "comment: ```sh\n/plan a\n\nb\n```\n/goal c\n```\nd\n```",
                "comment: ```sh\n/plan a\n\nb\n```\n\u{200B}/goal c\n```\nd\n```",
            ),
            (
                "9 | ```\n10 | /plan a\n11 | \n12 | ```\n13 | /goal b",
                "9 | ```\n10 | /plan a\n11 | \n12 | ```\n13 | \u{200B}/goal b",
            ),
            // A span of three backticks on one line opens no fence.
            (
                "```run /plan a``` then /goal b\n```\nc\n```",
                "```run /plan a``` then \u{200B}/goal b\n```\nc\n```",
            ),
            // Stray backticks in two paragraphs are no code span, nor is an open fence.
            (
                "a ` b\n\n/goal c\n\nd ` e",
                "a ` b\n\n\u{200B}/goal c\n\nd ` e",
            ),
            ("```\ncut off\n\n/goal c", "```\ncut off\n\n\u{200B}/goal c"),
        ] {
            assert_eq!(neutralize_slash_tokens(text), hidden);
            assert_eq!(neutralize_slash_tokens(hidden), hidden, "twice");
            assert_eq!(restore_slash_tokens(hidden), text);
        }
        for text in [
            "`/goal`",
            "``/goal``",
            "`ls /tmp`",
            "`run /goal now`",
            "a span ``over\ntwo ` /goal lines``",
            "```\n/goal\n```",
            "  ````md\n```\n/goal x\n```\n\n/plan y\n````",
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
            "Earlier: /goal a\n\nUser message:\n/goal b\n\n<conn_context>/goal c </conn_context> /goal d"
                .into(),
            vec![],
        );
        message.injected = conn_provider::InjectedText {
            before: "Earlier: /goal a\n\nUser message:\n".len(),
            after: "\n\n<conn_context>/goal c </conn_context> /goal d".len(),
            labels: vec![],
        };
        assert_eq!(
            antigravity_text(&message),
            "Earlier: \u{200B}/goal a\n\nUser message:\n/goal b\n\n<conn_context>/goal c </conn_context> \u{200B}/goal d"
        );
        // A chip's label sits among the words around it.
        let label = "[Thread: Fix /goal now; ref=x]";
        message.text = format!("/goal b {label} /plan c {label}");
        message.injected = conn_provider::InjectedText {
            labels: message
                .text
                .match_indices(label)
                .map(|(at, _)| at..at + label.len())
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            antigravity_text(&message),
            "/goal b [Thread: Fix \u{200B}/goal now; ref=x] /plan c [Thread: Fix \u{200B}/goal now; ref=x]"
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
            labels: vec![5..9999, 0..9999],
        };
        assert_eq!(antigravity_text(&message), message.text);
    }
}
