//! Claude's rules in the provider admission hook (Phase 2E-21). `commands::check_selection`
//! hands every selection on an enabled `claudeAgent` instance to [`check`], whatever the
//! instance's ID, on each path the hook covers: thread create and launch, `provider.switch`,
//! `thread.model-selection.set` with or without a session, a message with a selection, and an
//! idle thread's first run.
//!
//! One rule, read from the instance's current listing entry (`ServerConfig.providers`, what
//! `orchestrator_capabilities` reads), as the Claude provider's own model switch reads it
//! (`effort_refusal` in `conn-provider-claude`): an explicit effort must be one the model's
//! `effort` select lists now. Ultracode, as the retired `ultracode` level or as the toggle, runs
//! at `xhigh`, so it needs that choice. The listing already drops choices above the instance's
//! `maxEffortLevel` caps (`capClaudeCatalogEffort`), so a capped effort is refused here too. An
//! omitted, blank or `default` effort and a model without a populated `effort` select are left
//! to the provider. `commands::check_listed_model` refused an unlisted model before. Whether
//! Claude Code is new enough for a model is Claude Code's to say.
//!
//! A refusal names the instance, the model, and the refused value with the allowed choices,
//! never the prompt, and stays one line within the hook's public 512-byte bound. Its kind ([`SelectionRefusalKind`]) goes out in the error's cause: `/mcp` adds its
//! tool hints to this text instead of checking the selection again (Phase 2E-23).

use serde_json::Value;

use crate::commands::{SelectionRefusal, SelectionRefusalKind};

/// Claude's effort option, as its model descriptors name it.
const EFFORT: &str = "effort";

/// The toggle, and the retired effort level, that runs at `xhigh`.
const ULTRACODE: &str = "ultracode";

/// The hook's public refusal bound, in UTF-8 bytes (`commands::MAX_SELECTION_REFUSAL_BYTES`).
const MAX_REFUSAL_BYTES: usize = crate::commands::MAX_SELECTION_REFUSAL_BYTES;

/// The longest name a refusal repeats, in characters, as the hook's Codex refusal bounds it.
const MAX_NAME_CHARS: usize = 96;

/// Checks one normalized `selection` of `model` on Claude instance `instance` against its
/// listing `entry`. `Err` is the refusal.
pub(crate) fn check(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
) -> Result<(), SelectionRefusal> {
    match unsupported_effort(entry, instance, model, selection) {
        Some(message) => Err(SelectionRefusal {
            kind: SelectionRefusalKind::Effort,
            message,
        }),
        None => Ok(()),
    }
}

/// The refusal for an explicit effort the model's `effort` select does not list.
fn unsupported_effort(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
) -> Option<String> {
    let options = selection["options"].as_array()?;
    // The option a Claude turn reads: the first entry of its ID.
    let value = |id: &str| Some(&options.iter().find(|o| o["id"] == id)?["value"]);
    let listed = crate::commands::listed_model(entry["models"].as_array()?, model)?;
    let allowed: Vec<&str> = listed["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|d| d["id"] == EFFORT && d["type"] == "select")?["options"]
        .as_array()?
        .iter()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if allowed.is_empty() {
        return None;
    }
    let refused = |level: &&str| {
        !allowed.contains(level) && !(*level == ULTRACODE && allowed.contains(&"xhigh"))
    };
    let requested = value(EFFORT)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != "default")
        .filter(refused)
        .or_else(|| {
            let on = value(ULTRACODE).is_some_and(|v| *v == true);
            on.then_some(ULTRACODE).filter(refused)
        })?;
    Some(bounded(&format!(
        "Model {} on Claude instance {} does not support {EFFORT} \"{}\". Choose one \
         of: {}.",
        name(model),
        name(instance),
        name(requested),
        allowed
            .iter()
            .map(|choice| name(choice))
            .collect::<Vec<_>>()
            .join(", "),
    )))
}

/// A caller's or a listing's name as a refusal repeats it: one line, at most
/// [`MAX_NAME_CHARS`] characters.
fn name(text: &str) -> String {
    let mut out: String = text
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .take(MAX_NAME_CHARS)
        .collect();
    if text.chars().count() > MAX_NAME_CHARS {
        out.push('…');
    }
    out
}

/// Bounds a refusal to [`MAX_REFUSAL_BYTES`], cut at a character boundary.
fn bounded(text: &str) -> String {
    if text.len() <= MAX_REFUSAL_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_REFUSAL_BYTES - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text.get(..end).unwrap_or_default().to_owned();
    out.push('…');
    out
}
