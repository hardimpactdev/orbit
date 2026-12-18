//! The ACP providers' rule in the provider admission hook (Phase 2E-22): Grok CLI
//! (`grok agent stdio`, driver `grok`) and Antigravity (`agy`, driver `antigravity`).
//!
//! [`super::check_selection`] finds the listing entry by the selection's `instanceId` and picks
//! this rule by that entry's `driver`, never by the model name. Here an explicit model must be
//! one the instance lists under its exact slug, so a tiered ID (`gemini-3-pro-high`) is checked
//! as given and never mapped to another tier. A name the listing advertises in a model's
//! `aliases` (Antigravity's `antigravity-default` on its default model) is that model, as MCP's
//! `advertised_model` reads it. Each explicit option must be one the model advertises, with a
//! value it offers. Nothing is normalized, defaulted or substituted.
//!
//! Antigravity's [`ANTIGRAVITY_DEFAULT_MODEL`] is not an explicit model: it keeps the session's
//! own model (the provider's `model_switch`). It always passes. Its options are judged against
//! the model that carries the alias, when one does.
//!
//! What is left alone, as before: an omitted or blank model, an omitted, `null` or blank option
//! value, an instance whose entry lists no models (an Antigravity instance before its first
//! session), an entry whose status is not `ready` (its list is the settings' fallback, not the
//! CLI's: a Grok probe that is pending or failed), and the options of a model that advertises
//! no option descriptors.

use serde_json::Value;

use super::{SelectionRefusal, SelectionRefusalKind, refusal_name};

/// The driver ID of Grok CLI's provider instances.
pub(super) const GROK: &str = "grok";
/// The driver ID of Antigravity's provider instances.
pub(super) const ANTIGRAVITY: &str = "antigravity";
/// Antigravity's placeholder selection that keeps the session's own model
/// (`antigravity::DEFAULT_MODEL` in `conn-provider-acp`).
const ANTIGRAVITY_DEFAULT_MODEL: &str = "antigravity-default";

/// Checks one normalized `selection` against the listing `entry` of its instance, whose driver
/// is [`GROK`] or [`ANTIGRAVITY`]. `Err` is the bounded refusal text.
pub(super) fn check_acp_selection(
    entry: &Value,
    instance: &str,
    model: &str,
    selection: &Value,
) -> Result<(), SelectionRefusal> {
    let provider = match entry["driver"].as_str() {
        Some(ANTIGRAVITY) => "Antigravity",
        _ => "Grok",
    };
    let fallback = entry.get("status").is_some_and(|status| status != "ready");
    if model.trim().is_empty() || fallback {
        return Ok(());
    }
    let Some(models) = entry["models"].as_array().filter(|m| !m.is_empty()) else {
        return Ok(());
    };
    let Some(listed) = advertised_model(models, model) else {
        if provider == "Antigravity" && model == ANTIGRAVITY_DEFAULT_MODEL {
            return Ok(());
        }
        let slugs: Vec<&str> = models.iter().filter_map(|m| m["slug"].as_str()).collect();
        return Err(SelectionRefusal::new(
            SelectionRefusalKind::Model,
            &format!(
                "Model {} is not listed on {provider} instance {}. Choose one of: {}.",
                refusal_name(model),
                refusal_name(instance),
                choices(&slugs),
            ),
        ));
    };
    let Some(descriptors) = listed["capabilities"]["optionDescriptors"]
        .as_array()
        .filter(|d| !d.is_empty())
    else {
        return Ok(());
    };
    for option in selection["options"].as_array().into_iter().flatten() {
        let Some(id) = option["id"].as_str().filter(|id| !id.trim().is_empty()) else {
            continue;
        };
        let value = &option["value"];
        if value.is_null() || value.as_str().is_some_and(|v| v.trim().is_empty()) {
            continue;
        }
        let refuse = |kind, shown: &str, allowed: &[&str]| {
            Err(SelectionRefusal::new(
                kind,
                &format!(
                    "Model {} on {provider} instance {} does not support {} \"{}\". Choose one of: {}.",
                    refusal_name(model),
                    refusal_name(instance),
                    refusal_name(id),
                    refusal_name(shown),
                    choices(allowed),
                ),
            ))
        };
        let Some(descriptor) = descriptors.iter().find(|d| d["id"] == id) else {
            let ids: Vec<&str> = descriptors
                .iter()
                .filter_map(|d| d["id"].as_str())
                .collect();
            return Err(SelectionRefusal::new(
                SelectionRefusalKind::Option,
                &format!(
                    "Model {} on {provider} instance {} does not support option {}. Choose one of: {}.",
                    refusal_name(model),
                    refusal_name(instance),
                    refusal_name(id),
                    choices(&ids),
                ),
            ));
        };
        // The model's reasoning select is its effort, as `/mcp` picks it for a task's neutral
        // effort: the `reasoning` role, else Grok's `reasoningEffort`. Any other is an option.
        let kind = if descriptor["role"] == "reasoning"
            || (provider == "Grok" && id == "reasoningEffort")
        {
            SelectionRefusalKind::Effort
        } else {
            SelectionRefusalKind::Option
        };
        match descriptor["type"].as_str() {
            Some("select") => {
                let allowed = select_choices(&descriptor["options"]);
                // A select that offers no usable choice is left to the provider.
                if allowed.is_empty() {
                    continue;
                }
                match value.as_str() {
                    Some(v) if allowed.contains(&v) => {}
                    Some(v) => return refuse(kind, v, &allowed),
                    None => return refuse(kind, &value.to_string(), &allowed),
                }
            }
            Some("boolean") if !value.is_boolean() => {
                return refuse(
                    kind,
                    value.as_str().unwrap_or("non-boolean"),
                    &["true", "false"],
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// The listed model `model` names: its exact slug first, else a model that advertises it in
/// `aliases` (any case), as MCP's `create_threads::advertised_model` resolves it.
fn advertised_model<'a>(models: &'a [Value], model: &str) -> Option<&'a Value> {
    models.iter().find(|m| m["slug"] == model).or_else(|| {
        models.iter().find(|m| {
            m["aliases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|alias| alias.eq_ignore_ascii_case(model))
        })
    })
}

/// A select descriptor's choice IDs, grouped choices flattened in order.
fn select_choices(options: &Value) -> Vec<&str> {
    options
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|choice| match choice.get("options") {
            Some(Value::Array(group)) if choice.get("id").is_none() => group.iter().collect(),
            _ => vec![choice],
        })
        .filter_map(|choice| choice["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect()
}

/// The allowed choices as a refusal lists them.
fn choices(allowed: &[&str]) -> String {
    allowed
        .iter()
        .map(|choice| refusal_name(choice))
        .collect::<Vec<_>>()
        .join(", ")
}
