//! Claude's rules in the provider admission hook (Phase 2E-21). `commands::check_selection`
//! hands every selection on an enabled `claudeAgent` instance to [`check`], whatever the
//! instance's ID, on each path the hook covers: thread create and launch, `provider.switch`,
//! `thread.model-selection.set` with or without a session, a message with a selection, and an
//! idle thread's first run.
//!
//! Two rules, both read from the instance's current listing entry (`ServerConfig.providers`,
//! what `orchestrator_capabilities` reads), as the Claude provider's own model switch reads
//! them (`update_required_refusal`, `capped_effort_refusal` in `conn-provider-claude`):
//!
//! - A model the entry says needs a newer Claude Code is refused whatever the effort: no
//!   `models` entry with its exact slug, and one or more exact `updateRequiredModels` entries
//!   that all name the same nonblank `minVersion`. Anything less is left alone.
//! - An explicit ranked effort (`low` to `max`) must be one the model's `effort` select lists
//!   now. The listing already drops choices above the instance's `maxEffortLevel` caps
//!   (`capClaudeCatalogEffort`), so a capped effort is refused here too. An omitted or blank
//!   effort, a custom or prompt effort (`ultrathink`, the legacy `ultracode`), an unlisted
//!   model and a model without a populated `effort` select are left to the provider.
//!
//! A refusal names the instance, the model, and the refused value with the allowed choices or
//! the required version, never the prompt, and stays one line within the hook's public 512-byte
//! bound. Its kind ([`SelectionRefusalKind`]) goes out in the error's cause: `/mcp` adds its
//! tool hints to this text instead of checking the selection again (Phase 2E-23).

use serde_json::Value;

use crate::commands::{SelectionRefusal, SelectionRefusalKind};

/// Claude's effort option, as its model descriptors name it.
const EFFORT: &str = "effort";

/// The efforts with a rank, the only ones a listing's choices or a cap can rule out
/// (`effort_rank` in `conn-provider-claude`).
const RANKED_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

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
    let refused = |kind, message: String| SelectionRefusal { kind, message };
    if let Some(refusal) = update_required(entry, instance, model) {
        return Err(refused(SelectionRefusalKind::Model, refusal));
    }
    match unsupported_effort(entry, instance, model, selection) {
        Some(refusal) => Err(refused(SelectionRefusalKind::Effort, refusal)),
        None => Ok(()),
    }
}

/// The refusal for a model the entry gives explicit evidence needs a newer Claude Code.
/// Versions are not compared here: the status probe did that.
fn update_required(entry: &Value, instance: &str, model: &str) -> Option<String> {
    if model.trim().is_empty() {
        return None;
    }
    let listed = |key: &str| {
        entry[key]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter(move |m| m["slug"].as_str() == Some(model))
    };
    if listed("models").next().is_some() {
        return None;
    }
    let mut minimum = None;
    for required in listed("updateRequiredModels") {
        let min = required["minVersion"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())?;
        if minimum.is_some_and(|known| known != min) {
            return None;
        }
        minimum = Some(min);
    }
    let minimum = minimum?;
    let installed = entry["version"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" The instance reports Claude Code {}.", name(v)))
        .unwrap_or_default();
    Some(bounded(&format!(
        "Model {} on Claude instance {} requires Claude Code {} or newer.{installed} Update \
         Claude Code for this instance and refresh its provider status, or choose a model the \
         instance lists as available.",
        name(model),
        name(instance),
        name(minimum),
    )))
}

/// The refusal for an explicit ranked effort the model's `effort` select does not list.
fn unsupported_effort(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
) -> Option<String> {
    // The effort a Claude turn reads: the first `effort` entry, trimmed.
    let requested = selection["options"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == EFFORT)?["value"]
        .as_str()
        .map(str::trim)
        .filter(|e| RANKED_EFFORTS.contains(e))?;
    let allowed: Vec<&str> = entry["models"]
        .as_array()?
        .iter()
        .find(|m| m["slug"] == model)?["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|d| d["id"] == EFFORT && d["type"] == "select")?["options"]
        .as_array()?
        .iter()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if allowed.is_empty() || allowed.contains(&requested) {
        return None;
    }
    Some(bounded(&format!(
        "Model {} on Claude instance {} does not support {EFFORT} \"{requested}\". Choose one \
         of: {}.",
        name(model),
        name(instance),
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
