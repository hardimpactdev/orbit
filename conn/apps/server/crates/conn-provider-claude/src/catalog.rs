//! Claude's models and the selections that run on them.
//!
//! The Hub's catalog and Claude Code's own report say which models exist. A selection compiles
//! from what it asks for, by one set of rules for every Claude model, so a saved selection
//! keeps its model and options when no list has the model any more. Only a custom model from
//! the instance settings compiles against the options its entry declares.

use conn_provider::LiveManifest;
use serde_json::{Map, Value, json};

use crate::DRIVER;
use crate::status::{EffortCap, effort_ceiling, effort_rank};

/// `CLAUDE_EFFORT_LEVELS`: the levels Claude Code ranks, lowest first.
pub(crate) const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The names Claude Code routes to its newest release of a family.
pub(crate) const FAMILY_ALIASES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// `CompiledClaudeModelSelection`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compiled {
    pub api_model_id: String,
    pub effort: Option<String>,
    /// `ultrathink` when the prompt gets upstream's `Ultrathink:` prefix.
    pub prompt_effort: Option<String>,
    pub settings: Map<String, Value>,
}

/// The instance-specific models accepted by the Claude settings contract.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CustomModels(Vec<CustomModel>);

#[derive(Clone, Debug, PartialEq)]
struct CustomModel {
    slug: String,
    name: String,
    capabilities: Option<Value>,
}

impl CustomModels {
    pub(crate) fn parse(value: &Value) -> Self {
        let mut entries = Vec::<CustomModel>::new();
        for raw in value.as_array().into_iter().flatten() {
            let Some(slug) = raw
                .as_str()
                .or_else(|| raw["slug"].as_str())
                .map(str::trim)
                .filter(|slug| !slug.is_empty())
            else {
                continue;
            };
            if entries.iter().any(|entry| entry.slug == slug) {
                continue;
            }
            let name = raw["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug);
            let capabilities = raw["capabilities"].as_object().and_then(|caps| {
                let descriptors = match caps.get("optionDescriptors") {
                    None => Vec::new(),
                    Some(value) => value.as_array()?.clone(),
                };
                Some(with_ultracode_toggle(
                    serde_json::json!({"optionDescriptors": descriptors}),
                ))
            });
            entries.push(CustomModel {
                slug: slug.to_owned(),
                name: name.to_owned(),
                capabilities,
            });
        }
        Self(entries)
    }

    pub(crate) fn slugs(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|m| m.slug.as_str())
    }

    /// The snapshot overlays display names, then appends the instance's additional models.
    pub(crate) fn display(&self, mut models: Vec<Value>) -> Vec<Value> {
        for entry in &self.0 {
            if let Some(reported) = models.iter_mut().find(|m| m["slug"] == entry.slug) {
                if entry.name != entry.slug {
                    reported["name"] = Value::from(entry.name.as_str());
                }
            } else {
                models.push(json!({"slug": entry.slug, "name": entry.name, "isCustom": true,
                    "capabilities": entry.capabilities.clone().unwrap_or_else(|| json!({"optionDescriptors": []}))}));
            }
        }
        models
    }

    /// Whether `model` is this instance's own: configured, and not on the Hub's catalog.
    pub(crate) fn owns(&self, model: &str, manifest: &LiveManifest) -> bool {
        self.slugs().any(|slug| slug == model) && manifest.model(DRIVER, model).is_none()
    }

    /// [`crate::ClaudeConfig::compile`], under the instance's effort `caps`.
    pub(crate) fn compile(
        &self,
        selection: &Value,
        manifest: &LiveManifest,
        caps: &[EffortCap],
    ) -> Compiled {
        let model = selected_model(selection);
        let declared = self
            .0
            .iter()
            .find(|m| m.slug == model)
            .and_then(|m| m.capabilities.as_ref())
            .filter(|_| self.owns(model, manifest));
        match declared {
            Some(capabilities) => {
                let ceiling = effort_ceiling(caps, |key| key.eq_ignore_ascii_case(model));
                compile_declared(model, capabilities, options(selection), ceiling)
            }
            None => compile(selection),
        }
    }
}

/// `withUltracodeToggle`: a settings entry may name Ultracode as an effort level; the picker
/// shows it as a toggle, and a model that offered it keeps (or gains) `xhigh`.
fn with_ultracode_toggle(capabilities: Value) -> Value {
    let Some(descriptors) = capabilities["optionDescriptors"].as_array() else {
        return capabilities;
    };
    let Some(at) = descriptors.iter().position(|d| {
        d["id"] == "effort"
            && d["type"] == "select"
            && d["options"]
                .as_array()
                .is_some_and(|o| o.iter().any(|o| o["id"] == "ultracode"))
    }) else {
        return capabilities;
    };
    let effort = &descriptors[at];
    let options = effort["options"].as_array().cloned().unwrap_or_default();
    let default_id = effort["currentValue"]
        .as_str()
        .or_else(|| {
            options
                .iter()
                .find(|o| o["isDefault"] == true)
                .and_then(|o| o["id"].as_str())
        })
        .map(str::to_owned);
    let ultracode_by_default = default_id.as_deref() == Some("ultracode");
    let has_xhigh = options.iter().any(|o| o["id"] == "xhigh");
    let mut next_options = Vec::new();
    for option in options {
        let mut plain = option.clone();
        let was_default = plain
            .as_object_mut()
            .and_then(|o| o.remove("isDefault"))
            .is_some_and(|d| d == true);
        if option["id"] == "ultracode" {
            if !has_xhigh {
                let mut xhigh = serde_json::json!({"id": "xhigh", "label": "Extra High"});
                if was_default {
                    xhigh["isDefault"] = Value::Bool(true);
                }
                next_options.push(xhigh);
            }
            continue;
        }
        let keeps_default = if ultracode_by_default {
            option["id"] == "xhigh"
        } else {
            was_default
        };
        if keeps_default {
            plain["isDefault"] = Value::Bool(true);
        }
        next_options.push(plain);
    }
    let mut effort = effort.clone();
    if effort["currentValue"] == "ultracode" {
        effort["currentValue"] = Value::from("xhigh");
    }
    effort["options"] = Value::Array(next_options);
    let mut toggle =
        serde_json::json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"});
    if ultracode_by_default {
        toggle["currentValue"] = Value::Bool(true);
    }
    let mut next = descriptors.clone();
    next.splice(at..=at, [effort, toggle]);
    let mut capabilities = capabilities;
    capabilities["optionDescriptors"] = Value::Array(next);
    capabilities
}

fn selected_model(selection: &Value) -> &str {
    selection["model"].as_str().unwrap_or("default").trim()
}

fn options(selection: &Value) -> &[Value] {
    selection["options"].as_array().map_or(&[], Vec::as_slice)
}

/// Whether `id` names an Anthropic model, also behind a gateway or a Bedrock prefix.
pub(crate) fn is_claude_model(id: &str) -> bool {
    let id = id.rsplit('/').next().unwrap_or(id);
    crate::status::strip_backend_decoration(id).starts_with("claude-")
}

/// The window the thread chose with `contextWindow`; 1M runs under the `[1m]` suffix.
fn chosen_window(selections: &[Value]) -> Option<u64> {
    match raw_option(selections, "contextWindow").and_then(Value::as_str) {
        Some("1m") => Some(1_000_000),
        Some("200k") => Some(200_000),
        _ => None,
    }
}

/// The model ID a query gets for `selection`.
pub(crate) fn api_model_id(selection: &Value) -> String {
    let model = selected_model(selection);
    if chosen_window(options(selection)) == Some(1_000_000) && !model.ends_with("[1m]") {
        return format!("{model}[1m]");
    }
    model.to_owned()
}

/// Compiles a contract `ModelSelection` (as JSON) by rule. The effort goes out as the thread
/// keeps it: it was checked when it was chosen, and the Hub may have dropped the model since.
/// Without one Claude Code uses its own default.
pub fn compile(selection: &Value) -> Compiled {
    let model = selected_model(selection);
    let selections = options(selection);
    let chosen_bool = |id: &str| raw_option(selections, id).and_then(Value::as_bool);
    let requested = raw_option(selections, "effort")
        .and_then(Value::as_str)
        .map(str::trim);
    let mut ultracode = chosen_bool("ultracode");
    let effort = match requested {
        // The retired Ultracode level: `xhigh` with the toggle on.
        Some("ultracode") => {
            ultracode = ultracode.or(Some(true));
            Some("xhigh")
        }
        // `ultrathink` goes with the prompt, and `default` is Claude Code's own level.
        Some("ultrathink" | "default" | "") | None => None,
        Some(level) => Some(level),
    };
    let mut settings = Map::new();
    if let Some(thinking) = chosen_bool("thinking") {
        settings.insert("alwaysThinkingEnabled".into(), Value::Bool(thinking));
    }
    // Fast Mode costs more: only the thread turns it on, never the user's own CLI settings.
    let fast = chosen_bool("fastMode").or_else(|| is_claude_model(model).then_some(false));
    if let Some(fast) = fast {
        settings.insert("fastMode".into(), Value::Bool(fast));
    }
    if let Some(ultracode) = ultracode {
        settings.insert("ultracode".into(), Value::Bool(ultracode));
    }
    Compiled {
        api_model_id: api_model_id(selection),
        effort: effort.map(str::to_owned),
        prompt_effort: requested
            .filter(|effort| *effort == "ultrathink")
            .map(str::to_owned),
        settings,
    }
}

/// A custom model's selection against the options its settings entry declares. A default the
/// entry marks above `ceiling` is left out, so Claude Code picks one within its own cap. What
/// the thread chose goes out as it is.
fn compile_declared(
    model: &str,
    capabilities: &Value,
    selections: &[Value],
    ceiling: Option<usize>,
) -> Compiled {
    let descriptors = option_descriptors(capabilities, selections);
    let supports = |id: &str| {
        descriptors
            .iter()
            .any(|d| d["type"] == "boolean" && d["id"] == id)
    };
    let chosen_bool = |id: &str| raw_option(selections, id).and_then(Value::as_bool);
    let requested = raw_option(selections, "effort")
        .and_then(Value::as_str)
        .map(str::trim);
    let capped = |level: &str| {
        let rank = effort_rank(level);
        ceiling.is_some_and(|ceiling| rank.is_some_and(|rank| rank > ceiling))
    };
    let mut settings = Map::new();
    if supports("thinking")
        && let Some(thinking) = chosen_bool("thinking")
    {
        settings.insert("alwaysThinkingEnabled".into(), Value::Bool(thinking));
    }
    if supports("fastMode") {
        let fast = chosen_bool("fastMode").unwrap_or(false);
        settings.insert("fastMode".into(), Value::Bool(fast));
    }
    if let Some(ultracode) = descriptors
        .iter()
        .find(|d| d["id"] == "ultracode")
        .and_then(|d| d["currentValue"].as_bool())
        .filter(|on| {
            let chosen = chosen_bool("ultracode").is_some() || requested == Some("ultracode");
            !on || chosen || !capped("xhigh")
        })
    {
        settings.insert("ultracode".into(), Value::Bool(ultracode));
    }
    let injected = descriptors.iter().any(|d| {
        d["type"] == "select"
            && d["promptInjectedValues"]
                .as_array()
                .is_some_and(|values| values.iter().any(|v| v.as_str() == requested))
    });
    Compiled {
        api_model_id: model.to_owned(),
        effort: descriptors
            .iter()
            .find(|d| d["id"] == "effort")
            .and_then(current_value)
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|level| {
                let chosen = requested == Some(level.as_str())
                    || (requested == Some("ultracode") && level == "xhigh");
                chosen || !capped(level)
            }),
        prompt_effort: requested.filter(|_| injected).map(str::to_owned),
        settings,
    }
}

/// What the mapper needs of each model the turn may name: which are the instance's own, and
/// the aliases Claude Code reported.
pub(crate) fn turn_models(config: &crate::ClaudeConfig) -> Vec<Value> {
    let mut models: Vec<Value> = config
        .custom_models
        .slugs()
        .filter(|slug| config.custom_models.owns(slug, &config.model_manifest))
        .map(|slug| json!({"slug": slug, "isCustom": true}))
        .collect();
    for reported in &config.cli_models {
        match models.iter_mut().find(|m| m["slug"] == reported["slug"]) {
            Some(model) => model["aliases"] = reported["aliases"].clone(),
            None => models.push(json!({"slug": reported["slug"], "aliases": reported["aliases"]})),
        }
    }
    models
}

pub(crate) struct ModelContext {
    pub api_model_id: String,
    /// The window the thread chose, else the one it keeps for its model; `None` waits for
    /// Claude Code's report.
    pub window: Option<u64>,
}

pub(crate) fn model_context(
    models: &[Value],
    selection: &Value,
    kept: Option<u64>,
) -> ModelContext {
    let selected = selected_model(selection);
    if catalog_model(models, selected).is_some_and(|m| m["isCustom"] == true) {
        return ModelContext {
            api_model_id: selected.to_owned(),
            window: kept,
        };
    }
    ModelContext {
        api_model_id: api_model_id(selection),
        window: chosen_window(options(selection)).or(kept),
    }
}

/// The model `selected` names: its exact slug, else an alias in any case.
pub(crate) fn catalog_model<'a>(models: &'a [Value], selected: &str) -> Option<&'a Value> {
    let model = selected.trim();
    if model.is_empty() {
        return None;
    }
    models.iter().find(|m| m["slug"] == model).or_else(|| {
        models.iter().find(|m| {
            m["aliases"].as_array().is_some_and(|aliases| {
                aliases
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|a| a.eq_ignore_ascii_case(model))
            })
        })
    })
}

/// `getRawSelectionValueById`: the first selection with `id`, unless its value is null.
fn raw_option<'a>(selections: &'a [Value], id: &str) -> Option<&'a Value> {
    selections
        .iter()
        .find(|s| s["id"] == id)
        .map(|s| &s["value"])
        .filter(|v| !v.is_null())
}

/// `getProviderOptionDescriptors`: the capabilities' descriptors with the selections (and the
/// legacy Ultracode effort) applied as their current values.
fn option_descriptors(caps: &Value, selections: &[Value]) -> Vec<Value> {
    let base = caps["optionDescriptors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let selections = with_legacy_ultracode_effort(&base, selections);
    base.into_iter()
        .map(|descriptor| {
            let id = descriptor["id"].as_str().unwrap_or_default();
            let raw = raw_option(&selections, id)
                .or_else(|| descriptor.get("currentValue").filter(|v| !v.is_null()))
                .cloned();
            with_current_value(descriptor, raw)
        })
        .collect()
}

/// `withLegacyUltracodeEffort`: the Ultracode effort level runs at `xhigh` with the toggle on.
fn with_legacy_ultracode_effort(base: &[Value], selections: &[Value]) -> Vec<Value> {
    let has_toggle = base
        .iter()
        .any(|d| d["id"] == "ultracode" && d["type"] == "boolean");
    if raw_option(selections, "effort").and_then(Value::as_str) != Some("ultracode") || !has_toggle
    {
        return selections.to_vec();
    }
    let mut next: Vec<Value> = selections
        .iter()
        .map(|s| {
            if s["id"] == "effort" && s["value"] == "ultracode" {
                serde_json::json!({"id": "effort", "value": "xhigh"})
            } else {
                s.clone()
            }
        })
        .collect();
    if raw_option(selections, "ultracode").is_none() {
        next.push(serde_json::json!({"id": "ultracode", "value": true}));
    }
    next
}

/// `withDescriptorCurrentValue`.
fn with_current_value(mut descriptor: Value, raw: Option<Value>) -> Value {
    if descriptor["type"] == "boolean" {
        if let Some(value) = raw.filter(Value::is_boolean) {
            descriptor["currentValue"] = value;
        }
        return descriptor;
    }
    let current = match &raw {
        Some(Value::String(raw)) => resolve_choice(&descriptor, Some(raw)),
        _ => resolve_choice(&descriptor, descriptor["currentValue"].as_str()),
    };
    match (
        current.filter(|c| !c.is_empty()),
        descriptor.as_object_mut(),
    ) {
        (Some(current), _) => descriptor["currentValue"] = Value::String(current),
        (None, Some(fields)) => {
            fields.remove("currentValue");
        }
        (None, None) => {}
    }
    descriptor
}

/// The option a select descriptor marks as default.
fn default_choice(descriptor: &Value) -> Option<String> {
    descriptor["options"]
        .as_array()?
        .iter()
        .find(|o| o["isDefault"] == true)
        .and_then(|o| o["id"].as_str())
        .map(str::to_owned)
}

/// `resolveDescriptorChoiceValue`.
fn resolve_choice(descriptor: &Value, raw: Option<&str>) -> Option<String> {
    let fallback = || {
        descriptor["currentValue"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| default_choice(descriptor))
    };
    let Some(trimmed) = raw.map(str::trim).filter(|t| !t.is_empty()) else {
        return fallback();
    };
    let options = descriptor["options"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if options.is_empty() {
        return Some(trimmed.to_owned());
    }
    let offered = options.iter().any(|o| o["id"] == trimmed);
    let injected = descriptor["promptInjectedValues"]
        .as_array()
        .is_some_and(|values| values.iter().any(|v| v == trimmed));
    if injected && offered {
        return default_choice(descriptor);
    }
    if offered {
        return Some(trimmed.to_owned());
    }
    fallback()
}

/// `getProviderOptionCurrentValue` without a selection context.
fn current_value(descriptor: &Value) -> Option<Value> {
    if descriptor["type"] == "boolean" {
        return descriptor
            .get("currentValue")
            .filter(|v| v.is_boolean())
            .cloned();
    }
    descriptor["currentValue"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .or_else(|| default_choice(descriptor))
        .map(Value::String)
}

/// `canonicalClaudeSubagentModel`: the slug for an alias, and Claude Code's dated ID
/// (`claude-haiku-4-5-20251001`) without its date.
pub(crate) fn resolve_slug(models: &[Value], value: &str) -> String {
    let trimmed = value.trim();
    match catalog_model(models, trimmed).and_then(|m| m["slug"].as_str()) {
        Some(slug) => slug.to_owned(),
        None if is_claude_model(trimmed) => crate::status::strip_date_suffix(trimmed).to_owned(),
        None => value.to_owned(),
    }
}

/// `applyClaudePromptEffortPrefix`: trims the text, and prefixes `Ultrathink:` for the
/// `ultrathink` effort unless the text is a slash command or already has it.
pub fn prompt_text(text: &str, prompt_effort: Option<&str>) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || prompt_effort != Some("ultrathink") || is_slash_command(trimmed) {
        return trimmed.to_string();
    }
    if trimmed.starts_with("Ultrathink:") {
        return trimmed.to_string();
    }
    format!("Ultrathink:\n{trimmed}")
}

/// `/^\/[^\s/]+(?:\s|$)/u`.
fn is_slash_command(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    let name_len = rest
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(rest.len());
    name_len > 0
        && rest
            .get(name_len..)
            .and_then(|tail| tail.chars().next())
            .is_none_or(char::is_whitespace)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The shared AI Router fixture: Claude Opus 5.5 with its effort levels and 1M window.
    pub(crate) fn hub() -> LiveManifest {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../../contracts/ai-router-models.json"
        ))
        .unwrap();
        let live = LiveManifest::default();
        live.replace(serde_json::from_value(fixture["list"]["answer"]["catalog"].clone()).unwrap());
        live
    }

    fn selection(model: &str, options: Value) -> Value {
        json!({"instanceId": "claudeAgent", "model": model, "options": options})
    }

    fn compiled(model: &str, options: Value) -> Value {
        let c = compile(&selection(model, options));
        json!([c.api_model_id, c.effort, c.prompt_effort, c.settings])
    }

    /// No list has these models. A saved thread keeps its model, options and context size.
    #[test]
    fn a_selection_compiles_without_any_list() {
        let effort = |level: &str| json!([{"id": "effort", "value": level}]);
        for (model, options, expected) in [
            (
                "claude-next-9",
                json!([]),
                json!(["claude-next-9", null, null, {"fastMode": false}]),
            ),
            (
                "claude-next-9",
                json!([{"id": "effort", "value": "max"}, {"id": "fastMode", "value": true},
                    {"id": "ultracode", "value": true}]),
                json!(["claude-next-9", "max", null, {"fastMode": true, "ultracode": true}]),
            ),
            (
                "claude-next-9",
                effort("ultrathink"),
                json!(["claude-next-9", null, "ultrathink", {"fastMode": false}]),
            ),
            (
                "claude-next-9",
                effort("ultracode"),
                json!(["claude-next-9", "xhigh", null, {"fastMode": false, "ultracode": true}]),
            ),
            // A level the Hub offered until it dropped the model.
            (
                "claude-gone-1",
                effort("hyper"),
                json!(["claude-gone-1", "hyper", null, {"fastMode": false}]),
            ),
            (
                "claude-next-9",
                effort("default"),
                json!(["claude-next-9", null, null, {"fastMode": false}]),
            ),
            (
                "claude-sonnet-4-6",
                json!([{"id": "contextWindow", "value": "1m"}]),
                json!(["claude-sonnet-4-6[1m]", null, null, {"fastMode": false}]),
            ),
            (
                "claude-opus-4-6",
                json!([]),
                json!(["claude-opus-4-6", null, null, {"fastMode": false}]),
            ),
            (
                "claude-opus-4-6",
                json!([{"id": "contextWindow", "value": "200k"}]),
                json!(["claude-opus-4-6", null, null, {"fastMode": false}]),
            ),
            (
                "my-proxy-model",
                json!([{"id": "thinking", "value": false}, {"id": "effort", "value": "high"}]),
                json!(["my-proxy-model", "high", null, {"alwaysThinkingEnabled": false}]),
            ),
        ] {
            assert_eq!(
                compiled(model, options.clone()),
                expected,
                "{model} {options}"
            );
        }
    }

    #[test]
    fn a_custom_model_keeps_the_options_its_entry_declares() {
        let custom = CustomModels::parse(&json!([
            "bare",
            {"slug": "claude-opus-5-5", "capabilities": {"optionDescriptors": []}},
            {"slug": "declared", "capabilities": {"optionDescriptors": [
                {"id": "effort", "label": "Effort", "type": "select",
                 "promptInjectedValues": ["ultrathink"], "options": [
                    {"id": "low", "label": "Low"},
                    {"id": "high", "label": "High", "isDefault": true},
                    {"id": "ultrathink", "label": "Ultrathink"}]},
                {"id": "fastMode", "label": "Fast", "type": "boolean"}]}}]));
        let run =
            |model: &str, options: Value| custom.compile(&selection(model, options), &hub(), &[]);
        let default = run("declared", json!([{"id": "thinking", "value": true}]));
        assert_eq!(default.effort.as_deref(), Some("high"));
        assert_eq!(json!(default.settings), json!({"fastMode": false}));
        let prompt = run("declared", json!([{"id": "effort", "value": "ultrathink"}]));
        assert_eq!(prompt.effort.as_deref(), Some("high"));
        assert_eq!(prompt.prompt_effort.as_deref(), Some("ultrathink"));
        assert_eq!(
            run("bare", json!([])),
            Compiled {
                api_model_id: "bare".into(),
                ..Compiled::default()
            }
        );
        // The Hub lists this one, so its own rules apply.
        let max = json!([{"id": "effort", "value": "max"}]);
        assert_eq!(run("claude-opus-5-5", max).effort.as_deref(), Some("max"));
    }

    #[test]
    fn the_context_size_is_the_threads_choice_then_the_one_it_keeps() {
        let config = crate::ClaudeConfig {
            model_manifest: hub(),
            custom_models: CustomModels::parse(&json!(["sonnet"])),
            cli_models: vec![json!({"slug": "claude-sonnet-5-6", "aliases": ["sonnet", "Best"]})],
            ..Default::default()
        };
        let models = turn_models(&config);
        let window = |model: &str, options: Value, kept: Option<u64>| {
            model_context(&models, &selection(model, options), kept).window
        };
        let small = json!([{"id": "contextWindow", "value": "200k"}]);
        for model in ["claude-opus-5-5", "claude-opus-4-6", "claude-gone-1"] {
            assert_eq!(window(model, json!([]), Some(500_000)), Some(500_000));
            assert_eq!(window(model, small.clone(), Some(500_000)), Some(200_000));
            assert_eq!(window(model, json!([]), None), None);
        }
        assert_eq!(window("sonnet", small, None), None, "a custom model");
        assert_eq!(resolve_slug(&models, "sonnet"), "sonnet");
        assert_eq!(resolve_slug(&models, "best"), "claude-sonnet-5-6");
        assert_eq!(
            resolve_slug(&models, "claude-haiku-4-5-20251001"),
            "claude-haiku-4-5"
        );
        assert_eq!(resolve_slug(&[], "gpt-6-20251001"), "gpt-6-20251001");
    }

    #[test]
    fn prompt_text_follows_apply_claude_prompt_effort_prefix() {
        assert_eq!(prompt_text("  hi \n", None), "hi");
        assert_eq!(prompt_text("hi", Some("ultrathink")), "Ultrathink:\nhi");
        assert_eq!(
            prompt_text("/review now", Some("ultrathink")),
            "/review now"
        );
        assert_eq!(prompt_text("/a/b", Some("ultrathink")), "Ultrathink:\n/a/b");
        assert_eq!(
            prompt_text("Ultrathink: x", Some("ultrathink")),
            "Ultrathink: x"
        );
    }
}
