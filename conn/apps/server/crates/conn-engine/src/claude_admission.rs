//! Claude's rules in the provider admission hook (Phase 2E-21). `commands::check_selection`
//! hands every selection on an enabled `claudeAgent` instance to [`check`], whatever the
//! instance's ID, on each path the hook covers: thread create and launch, `provider.switch`,
//! `thread.model-selection.set` with or without a session, a message with a selection, and an
//! idle thread's first run.
//!
//! One rule, read from the instance's current listing entry (`ServerConfig.providers`, what
//! `orchestrator_capabilities` reads), as the Claude provider's own model switch reads it
//! (`effort_refusal` in `conn-provider-claude`): an explicit effort must be one the model's
//! `effort` select lists now. Ultracode, as the retired `ultracode` level or as the toggle,
//! runs at `xhigh`, so it needs that choice. The listing already drops choices above the
//! instance's `maxEffortLevel` caps (`capClaudeCatalogEffort`), and names the cap on the model
//! (`maxEffortLevel`), so a capped effort is refused here too, also on a model that lists no
//! efforts. Ultrathink must be on the list as well. An omitted, blank or `default` effort is
//! left to the provider, and so is any effort but those two modes on a model without a
//! populated `effort` select. Fast Mode needs the model's `fastMode` toggle, which follows what
//! Claude Code reports. A thread that ran and names its own mode again keeps it where the
//! listing says nothing of it, also once its model left the list; a mode it does not have is
//! refused there. `commands::check_listed_model` refused any other unlisted model before.
//! Whether Claude Code is new enough for a model is Claude Code's to say.
//!
//! A refusal names the instance, the model, and the refused value with the allowed choices,
//! never the prompt, and stays one line within the hook's public 512-byte bound. Its kind
//! ([`SelectionRefusalKind`]) goes out in the error's cause: `/mcp` adds its tool hints to this
//! text instead of checking the selection again (Phase 2E-23).

use serde_json::Value;

use crate::commands::{SelectionRefusal, SelectionRefusalKind};

/// Claude's effort option, as its model descriptors name it.
const EFFORT: &str = "effort";

/// The toggle, and the retired effort level, that runs at `xhigh`.
const ULTRACODE: &str = "ultracode";

/// The effort that goes in the prompt.
const ULTRATHINK: &str = "ultrathink";

/// The Fast Mode toggle.
const FAST_MODE: &str = "fastMode";

/// The levels a cap ranks, lowest first (`EFFORT_LEVELS` in `conn-provider-claude`).
const RANKED: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The hook's public refusal bound, in UTF-8 bytes (`commands::MAX_SELECTION_REFUSAL_BYTES`).
const MAX_REFUSAL_BYTES: usize = crate::commands::MAX_SELECTION_REFUSAL_BYTES;

/// The longest name a refusal repeats, in characters, as the hook's Codex refusal bounds it.
const MAX_NAME_CHARS: usize = 96;

/// Checks one normalized `selection` of `model` on Claude instance `instance` against its
/// listing `entry`. `own` is the saved selection of a thread that ran this model. `Err` is the
/// refusal.
pub(crate) fn check(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
    own: Option<&Value>,
) -> Result<(), SelectionRefusal> {
    let refused = unsupported_effort(entry, instance, model, selection, own)
        .map(|message| (SelectionRefusalKind::Effort, message))
        .or_else(|| {
            unsupported_fast_mode(entry, instance, model, selection, own)
                .map(|message| (SelectionRefusalKind::Option, message))
        });
    match refused {
        Some((kind, message)) => Err(SelectionRefusal { kind, message }),
        None => Ok(()),
    }
}

/// The option a Claude turn reads from `selection`: the first entry of its ID.
fn option<'a>(selection: &'a Value, id: &str) -> Option<&'a Value> {
    let options = selection["options"].as_array()?;
    Some(&options.iter().find(|o| o["id"] == id)?["value"])
}

/// The explicit effort of `selection`.
fn effort(selection: &Value) -> Option<&str> {
    option(selection, EFFORT)?
        .as_str()
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != "default")
}

fn is_on(selection: &Value, toggle: &str) -> bool {
    option(selection, toggle).is_some_and(|v| *v == true)
}

/// Whether a thread's `own` selection already runs `mode`.
fn keeps(own: &Value, mode: &str) -> bool {
    effort(own) == Some(mode) || (mode == ULTRACODE && is_on(own, ULTRACODE))
}

/// The model's listing row. A thread's own model that left the list has none, and so offers
/// nothing.
fn listed<'a>(entry: &'a Value, model: &str) -> &'a Value {
    let models = entry["models"].as_array().map_or(&[][..], Vec::as_slice);
    crate::commands::listed_model(models, model).unwrap_or(&Value::Null)
}

/// The refusal for Fast Mode on a model that has no such toggle.
fn unsupported_fast_mode(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
    own: Option<&Value>,
) -> Option<String> {
    let listed = listed(entry, model);
    let mut descriptors = listed["capabilities"]["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten();
    if !is_on(selection, FAST_MODE)
        || own.is_some_and(|own| is_on(own, FAST_MODE))
        || descriptors.any(|d| d["id"] == FAST_MODE && d["type"] == "boolean")
    {
        return None;
    }
    let mut text = format!(
        "Model {} on Claude instance {} does not support {FAST_MODE}.",
        name(model),
        name(instance),
    );
    if !crate::commands::is_discovered(entry) {
        text.push_str(crate::commands::NOT_DISCOVERED);
    }
    Some(bounded(&text))
}

/// The refusal for an explicit effort above the model's cap, or one its `effort` select does
/// not list.
fn unsupported_effort(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
    own: Option<&Value>,
) -> Option<String> {
    let listed = listed(entry, model);
    let allowed: Vec<&str> = listed["capabilities"]["optionDescriptors"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["id"] == EFFORT && d["type"] == "select")
        .and_then(|d| d["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    let rank = |level: &str| RANKED.iter().position(|ranked| *ranked == level);
    let cap = listed["maxEffortLevel"]
        .as_str()
        .filter(|c| rank(c).is_some());
    let refused = |level: &&str| {
        // Ultracode runs at `xhigh`.
        let runs = if *level == ULTRACODE { "xhigh" } else { *level };
        let capped = cap
            .and_then(rank)
            .zip(rank(runs))
            .is_some_and(|(cap, runs)| runs > cap);
        let offered = if allowed.is_empty() {
            !matches!(*level, ULTRACODE | ULTRATHINK) || own.is_some_and(|own| keeps(own, level))
        } else {
            allowed.contains(level) || (*level == ULTRACODE && allowed.contains(&runs))
        };
        capped || !offered
    };
    let requested = effort(selection).filter(refused).or_else(|| {
        is_on(selection, ULTRACODE)
            .then_some(ULTRACODE)
            .filter(refused)
    })?;
    let mut text = format!(
        "Model {} on Claude instance {} does not support {EFFORT} \"{}\".",
        name(model),
        name(instance),
        name(requested),
    );
    if !allowed.is_empty() {
        let choices: Vec<String> = allowed.iter().map(|choice| name(choice)).collect();
        text.push_str(&format!(" Choose one of: {}.", choices.join(", ")));
    } else if let Some(cap) = cap {
        text.push_str(&format!(" Its Claude settings allow up to {cap}."));
    }
    Some(bounded(&text))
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
