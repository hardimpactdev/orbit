//! Exact model admission shared by MCP tasks and the Orbit sidecar.
use serde_json::{Value, json};

#[derive(Debug)]
pub enum SelectionResolutionError {
    InvalidRequest(String),
    ModelRefused(String),
    EffortRefused(String),
}

impl SelectionResolutionError {
    /// Translate a late provider refusal from the engine's launch admission check.
    pub fn from_engine_error(error: &Value) -> Option<Self> {
        let refused = crate::tools::SelectionRefused::from_error(error)?;
        Some(match refused.kind {
            conn_engine::SelectionRefusalKind::Model => Self::ModelRefused(refused.message),
            conn_engine::SelectionRefusalKind::Effort
            | conn_engine::SelectionRefusalKind::Option => Self::EffortRefused(refused.message),
        })
    }
}

/// Codex's and Grok's effort option, as their model descriptors name it
/// (`mapCodexModelCapabilities`).
const CODEX_EFFORT: &str = "reasoningEffort";

/// Claude's effort option, as its model descriptors name it.
const CLAUDE_EFFORT: &str = "effort";

/// The select descriptor of `model` (an entry of the instance's listing) that carries its
/// reasoning effort, or `None` when the model advertises none or the entry is ambiguous.
///
/// A descriptor with the `reasoning` role is the one, whatever its ID (Antigravity's
/// `thought_level`, named by the agent's own option). Without that role, the driver's own
/// descriptor ID decides: `claudeAgent` `effort`; `codex` and `grok` `reasoningEffort`. A driver
/// that is not named here and sets no role has no effort. The instance's ID plays no part.
fn effort_descriptor<'a>(driver: &str, model: &'a Value) -> Option<&'a Value> {
    let selects = || {
        model["capabilities"]["optionDescriptors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["type"] == "select")
    };
    let mut reasoning = selects().filter(|d| d["role"] == "reasoning");
    if let Some(first) = reasoning.next() {
        return reasoning.next().is_none().then_some(first);
    }
    let id = match driver {
        "claudeAgent" => CLAUDE_EFFORT,
        "codex" | "grok" => CODEX_EFFORT,
        _ => return None,
    };
    selects().find(|d| d["id"] == id)
}

/// Checks a task's selection against the Conn Server's listing, then turns its neutral `effort` into
/// the model's effort option and removes `effort`. The caller removed `exact` already.
///
/// The instance's driver and the descriptor the model advertises pick the option
/// (`effort_descriptor`), so a custom instance ID works; tiered model IDs go as given. An
/// effort must be one of that descriptor's choices. Nothing is normalized, defaulted or
/// substituted: an instance the settings do not enable or a model not listed under its exact
/// slug is refused with the typed `task_refusal` `model_refused`, whether or not an effort is
/// asked for. A model with no effort descriptor, or an effort it does not list, is refused with
/// `effort_refused`. An `options` entry for the same option beside `effort` is an invalid
/// request.
pub fn resolve_model_selection(
    providers: &[Value],
    selection: &mut Value,
) -> Result<(), SelectionResolutionError> {
    use SelectionResolutionError::*;
    conn_provider::manifest::pin_selection(providers, selection)
        .map_err(|why| ModelRefused(why.to_owned()))?;
    let Some(map) = selection.as_object_mut() else {
        return Err(InvalidRequest(
            "A selection must be an object with an instanceId and a model.".into(),
        ));
    };
    let effort = map.remove("effort");
    let (Some(instance), Some(model)) = (
        selection["instanceId"].as_str(),
        selection["model"].as_str(),
    ) else {
        return Err(InvalidRequest(
            "A task's selection needs an instanceId and a model.".into(),
        ));
    };
    let provider = providers
        .iter()
        .find(|p| p["instanceId"] == instance && p["enabled"] != false)
        .ok_or_else(|| {
            ModelRefused(format!(
                "Provider instance {instance} is not available. orchestrator_capabilities lists the instances."
            ))
        })?;
    let listed = provider["models"]
        .as_array()
        .and_then(|models| models.iter().find(|m| m["slug"] == model))
        .ok_or_else(|| {
            ModelRefused(format!(
                "Model {model} is not listed on instance {instance}. orchestrator_capabilities lists the models."
            ))
        })?;
    let Some(effort) = effort else {
        // No effort: the model's own default stays, and no option is sent.
        return Ok(());
    };
    let requested = effort
        .as_str()
        .filter(|effort| !effort.trim().is_empty() && effort.trim() == *effort)
        .ok_or_else(|| {
            EffortRefused(
                "The selection's effort must be nonblank text without outer spaces.".to_owned(),
            )
        })?;
    let driver = provider["driver"].as_str().unwrap_or_default();
    let descriptor = effort_descriptor(driver, listed);
    let option = descriptor
        .and_then(|d| d["id"].as_str())
        .unwrap_or_default();
    let allowed: Vec<&str> = descriptor
        .and_then(|d| d["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .filter(|id| !id.trim().is_empty())
        .collect();
    if option.is_empty() || allowed.is_empty() {
        return Err(EffortRefused(format!(
            "Model {model} on {driver} instance {instance} lists no effort choices, so it takes no effort. orchestrator_capabilities lists each model's current options."
        )));
    }
    if !allowed.contains(&requested) {
        return Err(EffortRefused(format!(
            "Model {model} on {driver} instance {instance} does not support {option} \"{requested}\". Choose one of: {}. orchestrator_capabilities lists each model's current options.",
            allowed.join(", ")
        )));
    }
    let named = |id: &str| id.trim() == option;
    let given = match &selection["options"] {
        Value::Array(list) => list.iter().any(|o| o["id"].as_str().is_some_and(named)),
        Value::Object(map) => map.keys().any(|id| named(id)),
        _ => false,
    };
    if given {
        return Err(InvalidRequest(format!(
            "Pass the effort once: either effort or options.{option}, not both."
        )));
    }
    match &mut selection["options"] {
        Value::Array(list) => list.push(json!({"id": option, "value": requested})),
        Value::Object(map) => {
            map.insert(option.to_owned(), json!(requested));
        }
        options @ Value::Null => *options = json!({ option: requested }),
        _ => {
            return Err(InvalidRequest(
                "A selection's options must be an object or an array.".into(),
            ));
        }
    }
    Ok(())
}
