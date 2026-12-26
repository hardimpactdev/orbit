//! Claude's `ServerProvider` entry, probed as the upstream server probes it
//! (`checkClaudeProviderStatus` and `probeClaudeCapabilities` in
//! `apps/server/src/provider/ClaudeProvider.ts`, `buildServerProvider` and
//! `withInstanceIdentity` from `provider-core`).
//!
//! The probe runs `claude --version` (20 s), then the capabilities probe in the SDK host
//! (`probeCapabilities`, 25 s): the official SDK starts the CLI with a prompt that never
//! yields, so the CLI initializes and no request reaches the API. The host hands back the
//! account status the SDK reports (email, subscription, token source; never a token), the
//! slash commands and models, the usage windows and each settings source's effort caps. The
//! entry lists the models Claude Code reports and the instance's own; the provider adds the
//! Hub's ([`finish_models`] completes each list).
//!
//! Not ported, on purpose: reset credits (`readClaudeResetCredits` calls Anthropic's API) and
//! the organization id (`readClaudeOrganizationId` reads Claude's account file), the version
//! advisory (a registry lookup), skills discovery and custom models.
//!
//! Each settings source's effort caps (`maxEffortLevel`, and per model in `modelSettings`)
//! trim the ranked effort choices the entry advertises (`capClaudeCatalogEffort`): every
//! ceiling that applies to a model holds, a model key matches a slug or an alias as a
//! selection does, and a default above the ceiling is dropped. Prompt values such as
//! `ultrathink` and boolean options are not ranked and stay. A failed probe caps nothing.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value, json};

use conn_provider_support::instance::{InstanceEnv, InstanceEnvelope};
use conn_provider_support::probe::{CommandError, CommandOutput, spawn_and_collect};

use crate::DRIVER;
use crate::catalog::{EFFORT_LEVELS, FAMILY_ALIASES};

/// `CLAUDE_VERSION_CHECK_TIMEOUT_MS`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
/// `CAPABILITIES_PROBE_TIMEOUT_MS`.
const CAPABILITIES_TIMEOUT: Duration = Duration::from_secs(25);
/// Room for the host's own start beside the probe's deadline.
const HOST_CALL_SLACK: Duration = Duration::from_secs(15);
const DISPLAY_NAME: &str = "Claude";

/// `ClaudeSettings` as the instance's `providerInstances` entry gives it.
#[derive(Clone, Debug, PartialEq)]
pub struct StatusSettings {
    pub enabled: bool,
    /// `binaryPath`, `~` expanded; `claude` when empty.
    pub binary_path: String,
    /// `homePath`, trimmed; empty keeps the inherited `CLAUDE_CONFIG_DIR`.
    pub home_path: String,
    pub display_name: Option<String>,
    pub accent_color: Option<String>,
    pub custom_models: crate::catalog::CustomModels,
    /// The instance's `environment` entries with a value, in order. `Debug` prints names only.
    pub environment: InstanceEnv,
}

impl Default for StatusSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            binary_path: "claude".into(),
            home_path: String::new(),
            display_name: None,
            accent_color: None,
            custom_models: Default::default(),
            environment: InstanceEnv::default(),
        }
    }
}

impl StatusSettings {
    /// From the `providerInstances[id]` envelope (`None`: the default instance, unconfigured).
    /// An explicit `false` on the envelope or in the config wins; Claude is on by default.
    pub fn from_instance(entry: Option<&Value>) -> Self {
        let Some(entry) = entry else {
            return Self::default();
        };
        let envelope = InstanceEnvelope::parse(Some(entry), true);
        Self {
            enabled: envelope.enabled,
            binary_path: envelope.config_str("binaryPath").map_or_else(
                || "claude".into(),
                |p| conn_provider_support::instance::expand_home(&p),
            ),
            home_path: envelope.config_str("homePath").unwrap_or_default(),
            display_name: envelope.display_name,
            accent_color: envelope.accent_color,
            custom_models: crate::catalog::CustomModels::parse(&envelope.config["customModels"]),
            environment: envelope.environment,
        }
    }

    /// `resolveClaudeHomePath`.
    fn resolved_home(&self, environment: &[(String, String)]) -> PathBuf {
        if !self.home_path.is_empty() {
            return crate::launch::expand_home(&self.home_path);
        }
        match get(environment, "CLAUDE_CONFIG_DIR").map(str::trim) {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => crate::launch::expand_home("~/.claude"),
        }
    }
}

fn get<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn set(env: &mut Vec<(String, String)>, name: &str, value: &str) {
    env.retain(|(k, _)| k != name);
    env.push((name.to_owned(), value.to_owned()));
}

/// `mergeClaudeProcessEnvironment`, then `makeClaudeEnvironment`: the host environment with
/// Upstream's changes, the instance's entries, the settings entrypoint, and `CLAUDE_CONFIG_DIR` for
/// a `homePath`.
fn process_environment(
    settings: &StatusSettings,
    host: Vec<(String, String)>,
    settings_entrypoint: Option<String>,
) -> Vec<(String, String)> {
    let config = crate::ClaudeConfig {
        home_path: (!settings.home_path.is_empty())
            .then(|| crate::launch::expand_home(&settings.home_path)),
        instance_env: settings.environment.clone(),
        ..crate::ClaudeConfig::default()
    };
    let mut env = crate::launch::query_env(&config, "", false, host, settings_entrypoint);
    env.remove(crate::launch::AGENT_THREAD_ENV);
    env.into_iter()
        .filter_map(|(k, v)| Some((k, v.as_str()?.to_owned())))
        .collect()
}

/// `providerProbeEnvironment`.
fn probe_environment(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = env.to_vec();
    set(&mut env, "MISE_OFFLINE", "1");
    env
}

/// `resolveProviderProbeTimeoutMs("claude", …)`: an override only lengthens a timeout.
fn probe_timeout(default: Duration, environment: &[(String, String)]) -> Duration {
    let default_ms = u64::try_from(default.as_millis()).unwrap_or(u64::MAX);
    get(environment, "CONN_CLAUDE_PROBE_TIMEOUT_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|ms| *ms > default_ms && *ms <= 2_147_483_647)
        .map_or(default, Duration::from_millis)
}

// ---- Versions ----

/// `parseSemver` → (major, minor, patch, prerelease).
fn parse_semver(value: &str) -> Option<(u64, u64, u64, Vec<String>)> {
    let without_build = value.trim().split('+').next().unwrap_or("");
    let (main, pre) = match without_build.split_once('-') {
        Some((main, pre)) => (main, pre),
        None => (without_build, ""),
    };
    let mut segments: Vec<&str> = main
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    while !segments.is_empty() && segments.len() < 3 {
        segments.push("0");
    }
    let first = segments.first().map(|s| s.trim_start_matches('v'));
    let [_, minor, patch] = segments.as_slice() else {
        return None;
    };
    let number = |s: &str| -> Option<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    let prerelease = pre
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    Some((number(first?)?, number(minor)?, number(patch)?, prerelease))
}

/// `compareSemverVersions`.
pub(crate) fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (Some(l), Some(r)) = (parse_semver(left), parse_semver(right)) else {
        return left.cmp(right);
    };
    let main = (l.0, l.1, l.2).cmp(&(r.0, r.1, r.2));
    if main != Ordering::Equal {
        return main;
    }
    match (l.3.is_empty(), r.3.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        _ => {}
    }
    for index in 0..l.3.len().max(r.3.len()) {
        let (Some(a), Some(b)) = (l.3.get(index), r.3.get(index)) else {
            return if l.3.len() < r.3.len() {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        };
        let numeric = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        let order = match (numeric(a), numeric(b)) {
            (true, true) => a
                .parse::<u64>()
                .unwrap_or(0)
                .cmp(&b.parse::<u64>().unwrap_or(0)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => a.cmp(b),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

/// `parseCliVersionResult` with `parseGenericCliVersion`: the first `x.y.z` (after an
/// optional `v`) in stdout and stderr, only for a run that exited 0.
fn parse_version(result: &CommandOutput) -> Option<String> {
    if result.code != 0 {
        return None;
    }
    let text = format!("{}\n{}", result.stdout, result.stderr);
    let bytes = text.as_bytes();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while start < bytes.len() {
        let at_boundary = start == 0 || bytes.get(start - 1).is_none_or(|b| !word(*b));
        let digits_at = if bytes.get(start) == Some(&b'v') {
            start + 1
        } else {
            start
        };
        if at_boundary && bytes.get(digits_at).is_some_and(u8::is_ascii_digit) {
            let mut end = digits_at;
            let mut dots = 0;
            let mut last_digit = false;
            while let Some(b) = bytes.get(end) {
                if b.is_ascii_digit() {
                    last_digit = true;
                } else if *b == b'.' && last_digit && dots < 2 {
                    dots += 1;
                    last_digit = false;
                } else {
                    break;
                }
                end += 1;
            }
            if dots == 2 && last_digit && bytes.get(end).is_none_or(|b| !word(*b)) {
                return text.get(digits_at..end).map(str::to_owned);
            }
        }
        start += 1;
    }
    None
}

// ---- Capabilities ----

/// What the host's `probeCapabilities` returned (`ClaudeCapabilitiesProbe`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capabilities {
    pub email: Option<String>,
    pub subscription_type: Option<String>,
    pub token_source: Option<String>,
    pub api_key_source: Option<String>,
    pub api_provider: Option<String>,
    pub slash_commands: Vec<Value>,
    pub models: Vec<Value>,
    pub usage: Option<Value>,
    pub usage_checked_at: Option<String>,
    pub effort_caps: Vec<EffortCap>,
}

/// `ClaudeEffortCapSource`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EffortCap {
    pub max: Option<String>,
    pub per_model: Vec<(String, String)>,
}

/// `caps` with each model key that is an alias as the model Claude Code runs for it. The
/// listing gives an alias to the Hub's version of the family, or to none.
fn resolve_cap_models(mut caps: Vec<EffortCap>, reported: &[Value]) -> Vec<EffortCap> {
    for (key, _) in caps.iter_mut().flat_map(|cap| &mut cap.per_model) {
        let model = crate::catalog::catalog_model(reported, key);
        if let Some(slug) = model.and_then(|m| m["slug"].as_str()) {
            *key = slug.to_owned();
        }
    }
    caps
}

fn non_empty(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `dedupeSlashCommands`: one per name, case-insensitive; a later one fills what is missing.
fn dedupe_commands(commands: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for command in commands {
        let Some(name) = non_empty(&command["name"]) else {
            continue;
        };
        let key = name.to_lowercase();
        match out
            .iter_mut()
            .find(|c| c["name"].as_str().map(str::to_lowercase).as_deref() == Some(&key))
        {
            None => {
                let mut command = command;
                command["name"] = json!(name);
                out.push(command);
            }
            Some(existing) => {
                if existing.get("description").is_none()
                    && let Some(d) = command.get("description").filter(|d| d.is_string())
                {
                    existing["description"] = d.clone();
                }
                if existing.pointer("/input/hint").is_none()
                    && let Some(h) = command.pointer("/input/hint").filter(|h| h.is_string())
                {
                    existing["input"] = json!({"hint": h});
                }
            }
        }
    }
    out
}

/// `parseClaudeInitializationCommands`.
fn init_commands(commands: &Value) -> Vec<Value> {
    let parsed = commands
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|command| {
            let name = non_empty(&command["name"])?;
            let mut out = json!({"name": name});
            if let Some(description) = non_empty(&command["description"]) {
                out["description"] = json!(description);
            }
            if let Some(hint) = non_empty(&command["argumentHint"]) {
                out["input"] = json!({"hint": hint});
            }
            Some(out)
        })
        .collect();
    dedupe_commands(parsed)
}

fn effort_cap(settings: &Value) -> Option<EffortCap> {
    let level = |v: &Value| {
        v.as_str()
            .filter(|l| EFFORT_LEVELS.contains(l))
            .map(str::to_owned)
    };
    let max = level(&settings["maxEffortLevel"]);
    let per_model: Vec<(String, String)> = settings["modelSettings"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(model, entry)| Some((model.clone(), level(&entry["maxEffortLevel"])?)))
        .collect();
    (max.is_some() || !per_model.is_empty()).then_some(EffortCap { max, per_model })
}

/// The rank of a ranked effort level; `None` for a prompt value or anything else.
pub(crate) fn effort_rank(level: &str) -> Option<usize> {
    EFFORT_LEVELS.iter().position(|l| *l == level)
}

/// `capClaudeCatalogEffort`: each model's ranked effort choices above the lowest ceiling that
/// applies to it go. A model key names a model as a selection does: its slug, else an alias in
/// any case. A model no ceiling trims is returned as it was.
fn cap_effort(models: Vec<Value>, caps: &[EffortCap]) -> Vec<Value> {
    if caps.is_empty() {
        return models;
    }
    let target =
        |key: &str| crate::catalog::catalog_model(&models, key).and_then(|m| m["slug"].as_str());
    let ceilings: Vec<Option<usize>> = models
        .iter()
        .map(|model| effort_ceiling(caps, |key| target(key) == model["slug"].as_str()))
        .collect();
    models
        .into_iter()
        .zip(ceilings)
        .map(|(model, ceiling)| match ceiling {
            Some(ceiling) => cap_model(model, ceiling),
            None => model,
        })
        .collect()
}

/// The lowest ceiling of `caps` on the model that `names` recognizes a cap's key for.
pub(crate) fn effort_ceiling(caps: &[EffortCap], names: impl Fn(&str) -> bool) -> Option<usize> {
    let own = caps.iter().flat_map(|c| &c.per_model);
    own.filter(|(key, _)| names(key))
        .map(|(_, level)| level)
        .chain(caps.iter().filter_map(|c| c.max.as_ref()))
        .filter_map(|level| effort_rank(level))
        .min()
}

/// One model's `effort` select without the ranked choices above `ceiling`; untouched when
/// none is above it. Ultracode runs at `xhigh`, so a ceiling below that takes its toggle too.
/// The model names its ceiling (`maxEffortLevel`), which holds without a select as well.
fn cap_model(mut model: Value, ceiling: usize) -> Value {
    // The highest level limits nothing.
    if let (Some([level, _, ..]), Some(fields)) =
        (EFFORT_LEVELS.get(ceiling..), model.as_object_mut())
    {
        fields.insert("maxEffortLevel".into(), json!(level));
    }
    let above = |option: &Value| {
        option["id"]
            .as_str()
            .and_then(effort_rank)
            .is_some_and(|rank| rank > ceiling)
    };
    let Some(descriptors) = model
        .pointer_mut("/capabilities/optionDescriptors")
        .and_then(Value::as_array_mut)
    else {
        return model;
    };
    let mut emptied = false;
    for descriptor in descriptors.iter_mut() {
        if descriptor["id"] != "effort" || descriptor["type"] != "select" {
            continue;
        }
        let Some(options) = descriptor.get_mut("options").and_then(Value::as_array_mut) else {
            continue;
        };
        if !options.iter().any(above) {
            continue;
        }
        // The default is an optional flag: a removed choice takes it with it.
        options.retain(|o| !above(o));
        emptied |= options.is_empty();
        let current_removed = descriptor["currentValue"]
            .as_str()
            .and_then(effort_rank)
            .is_some_and(|rank| rank > ceiling);
        if current_removed && let Some(fields) = descriptor.as_object_mut() {
            fields.remove("currentValue");
        }
    }
    if effort_rank("xhigh").is_some_and(|xhigh| ceiling < xhigh) {
        descriptors.retain(|d| d["id"] != "ultracode");
    }
    // A select the ceiling left without choices would accept any value, so it goes.
    if emptied {
        descriptors.retain(|d| {
            d["id"] != "effort"
                || d["type"] != "select"
                || d["options"].as_array().is_none_or(|o| !o.is_empty())
        });
    }
    model
}

impl Capabilities {
    /// Reads the host's answer; only the listed account fields are kept.
    pub fn from_host(value: &Value) -> Self {
        let account = &value["account"];
        let field = |k: &str| account[k].as_str().map(str::to_owned);
        let settings = &value["settings"];
        let effort_caps = match settings.get("sources").and_then(Value::as_array) {
            Some(sources) => sources
                .iter()
                .filter_map(|s| effort_cap(&s["settings"]))
                .collect(),
            None => effort_cap(&settings["effective"]).into_iter().collect(),
        };
        Self {
            email: field("email"),
            subscription_type: field("subscriptionType"),
            token_source: field("tokenSource"),
            api_key_source: field("apiKeySource"),
            api_provider: field("apiProvider"),
            slash_commands: init_commands(&value["commands"]),
            models: value["models"].as_array().cloned().unwrap_or_default(),
            usage: value.get("usage").filter(|u| u.is_object()).cloned(),
            usage_checked_at: value["usageCheckedAt"].as_str().map(str::to_owned),
            effort_caps,
        }
    }

    /// `claudeAuthStatus`: only `tokenSource: "none"` with nothing else disproves auth.
    fn authenticated(&self) -> bool {
        if self
            .api_provider
            .as_deref()
            .is_some_and(|p| p != "firstParty")
        {
            return true;
        }
        if self.token_source.as_deref() != Some("none") {
            return true;
        }
        let api_key = self
            .api_key_source
            .as_deref()
            .is_some_and(|s| !s.is_empty() && s != "none");
        api_key
            || self.email.as_deref().is_some_and(|e| !e.is_empty())
            || self
                .subscription_type
                .as_deref()
                .is_some_and(|s| !s.is_empty())
    }
}

fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|p| !p.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                let mut word: String = first.to_uppercase().collect();
                word.push_str(&chars.as_str().to_lowercase());
                word
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn squash(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| !(c.is_whitespace() || *c == '_' || *c == '-'))
        .collect()
}

/// `claudeSubscriptionLabel`.
fn subscription_label(subscription: &str) -> Option<String> {
    let normalized = squash(subscription);
    if normalized.is_empty() {
        return None;
    }
    Some(
        match normalized.as_str() {
            "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
                "Max"
            }
            "claudemax20xsubscription" | "max20" => "Ultra",
            "claudeenterprisesubscription" | "enterprise" => "Enterprise",
            "claudeteamsubscription" | "team" => "Team",
            "claudeprosubscription" | "pro" => "Pro",
            "claudefreesubscription" | "free" => "Free",
            _ => return Some(title_case(subscription)),
        }
        .to_owned(),
    )
}

/// `claudeAuthMetadata` and `apiProviderAuthMetadata`.
fn auth_metadata(capabilities: &Capabilities) -> Option<(String, String)> {
    if capabilities.api_provider.as_deref() == Some("bedrock") {
        return Some(("bedrock".into(), "Amazon Bedrock".into()));
    }
    let method = capabilities.token_source.as_deref().map(squash);
    if matches!(
        method.as_deref(),
        Some("apikey" | "anthropicapikey" | "anthropicauthtoken")
    ) {
        return Some(("apiKey".into(), "Claude API Key".into()));
    }
    let subscription = capabilities
        .subscription_type
        .as_deref()
        .filter(|s| !s.is_empty())?;
    let label = subscription_label(subscription).unwrap_or_else(|| title_case(subscription));
    let normalized = squash(&label);
    let label = match (
        normalized.starts_with("claude"),
        normalized.ends_with("subscription"),
    ) {
        (true, true) => label,
        (true, false) => format!("{label} Subscription"),
        (false, true) => format!("Claude {label}"),
        (false, false) => format!("Claude {label} Subscription"),
    };
    Some((subscription.to_owned(), label))
}

// ---- Usage limits (`claudeUsageResponseToLimits`) ----

fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

/// An ISO date as upstream's `DateTime.formatIso` writes it, or `None` when it does not parse.
fn iso(value: &Value) -> Option<String> {
    let text = value.as_str().filter(|s| !s.is_empty())?;
    let ms = conn_support::time::millis_from_iso(text)?;
    Some(conn_support::time::iso_from_millis(ms))
}

fn window(
    id: &str,
    kind: &str,
    label: &str,
    mins: u64,
    used: f64,
    resets: Option<String>,
) -> Value {
    let mut window = json!({
        "id": id, "kind": kind, "label": label, "windowDurationMins": mins,
        "usedPercent": clamp_percent(used),
    });
    if let Some(resets) = resets {
        window["resetsAt"] = json!(resets);
    }
    window
}

fn percent_of(used: &Value, limit: &Value) -> Option<f64> {
    let (used, limit) = (used.as_f64()?, limit.as_f64()?);
    if !used.is_finite() || !limit.is_finite() || used < 0.0 || limit <= 0.0 {
        return None;
    }
    let percent = used / limit * 100.0;
    percent.is_finite().then(|| clamp_percent(percent))
}

fn spend_percent(limits: &Value) -> Option<f64> {
    let spend = &limits["spend"];
    let money = |m: &Value| {
        m["amount_minor"].as_u64().is_some()
            && m["currency"].as_str().is_some_and(|c| !c.is_empty())
            && m["exponent"].as_u64().is_some()
    };
    if spend["enabled"] == true
        && money(&spend["used"])
        && money(&spend["limit"])
        && spend["used"]["currency"].as_str().map(str::trim)
            == spend["limit"]["currency"].as_str().map(str::trim)
        && spend["used"]["exponent"] == spend["limit"]["exponent"]
        && let Some(percent) = percent_of(
            &spend["used"]["amount_minor"],
            &spend["limit"]["amount_minor"],
        )
    {
        return Some(percent);
    }
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] != true {
        return None;
    }
    let percent = percent_of(&extra["used_credits"], &extra["monthly_limit"])
        .or_else(|| extra["utilization"].as_f64())?;
    (percent.is_finite() && percent >= 0.0).then(|| clamp_percent(percent))
}

fn usage_limits(usage: Option<&Value>, checked_at: &str) -> Value {
    let unavailable = |reason: &str| json!({"checkedAt": checked_at, "windows": [], "unavailable": {"reason": reason}});
    let Some(usage) = usage else {
        return unavailable("probeFailed");
    };
    let available = usage["rate_limits_available"] == true;
    let limits = &usage["rate_limits"];
    if !available || !limits.is_object() {
        return unavailable(if available {
            "probeFailed"
        } else {
            "unsupported"
        });
    }
    let mut windows = Vec::new();
    for (id, kind, label, mins) in [
        ("five_hour", "session", "Session", 300),
        ("seven_day", "weekly", "Weekly", 7 * 24 * 60),
    ] {
        if let Some(used) = limits[id]["utilization"].as_f64() {
            windows.push(window(
                id,
                kind,
                label,
                mins,
                used,
                iso(&limits[id]["resets_at"]),
            ));
        }
    }
    for entry in limits["model_scoped"].as_array().into_iter().flatten() {
        let (Some(name), Some(used)) = (
            entry["display_name"].as_str(),
            entry["utilization"].as_f64(),
        ) else {
            continue;
        };
        let token: String = name
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .collect::<Vec<_>>()
            .join("_");
        windows.push(window(
            &format!("seven_day_{token}"),
            "weekly",
            &format!("Weekly · {name}"),
            7 * 24 * 60,
            used,
            iso(&entry["resets_at"]),
        ));
    }
    if let Some(percent) = spend_percent(limits) {
        windows.push(json!({"id": "monthly_spend", "kind": "monthly",
            "label": "Monthly spend", "usedPercent": percent}));
    }
    let rank = |w: &Value| match w["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    windows.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    let mut out = json!({"checkedAt": checked_at, "windows": windows});
    let extra = &limits["extra_usage"];
    if extra["is_enabled"] == true && extra["monthly_limit"].as_f64() == Some(0.0) {
        out["zeroSpendCap"] = json!(true);
    }
    out
}

// ---- The entry ----

struct Probe {
    installed: bool,
    version: Option<String>,
    status: &'static str,
    auth: Value,
    message: Option<String>,
    usage_limits: Option<Value>,
}

/// `buildServerProvider` with Claude's presentation, then `withInstanceIdentity`.
fn build_entry(
    instance_id: &str,
    settings: &StatusSettings,
    group_key: &str,
    checked_at: &str,
    models: Vec<Value>,
    slash_commands: Vec<Value>,
    probe: Probe,
) -> Value {
    let mut entry = Map::new();
    entry.insert("displayName".into(), json!(DISPLAY_NAME));
    entry.insert("showInteractionModeToggle".into(), json!(true));
    entry.insert("reportsContextWindow".into(), json!(true));
    entry.insert("enabled".into(), json!(settings.enabled));
    entry.insert("installed".into(), json!(probe.installed));
    entry.insert("version".into(), json!(probe.version));
    let status = if settings.enabled {
        probe.status
    } else {
        "disabled"
    };
    entry.insert("status".into(), json!(status));
    entry.insert("auth".into(), probe.auth);
    entry.insert(
        "setup".into(),
        json!({"canAuthenticate": false, "canInstall": false}),
    );
    entry.insert("checkedAt".into(), json!(checked_at));
    if let Some(message) = probe.message {
        entry.insert("message".into(), json!(message));
    }
    entry.insert("models".into(), Value::Array(models));
    entry.insert("slashCommands".into(), Value::Array(slash_commands));
    entry.insert("skills".into(), json!([]));
    if let Some(limits) = probe.usage_limits {
        entry.insert("usageLimits".into(), limits);
    }
    entry.insert("instanceId".into(), json!(instance_id));
    entry.insert("driver".into(), json!(DRIVER));
    if let Some(name) = &settings.display_name {
        entry.insert("displayName".into(), json!(name));
    }
    if let Some(color) = &settings.accent_color {
        entry.insert("accentColor".into(), json!(color));
    }
    entry.insert("continuation".into(), json!({"groupKey": group_key}));
    Value::Object(entry)
}

fn unknown_auth() -> Value {
    json!({"status": "unknown"})
}

fn compact_command() -> Value {
    json!({"name": "compact", "description": "Summarize the conversation and reduce context usage"})
}

/// `stripClaudeContextWindowSuffix` without lowercasing: a trailing `[...]` goes.
fn strip_context_window_suffix(id: &str) -> &str {
    match (id.ends_with(']'), id.rfind('[')) {
        (true, Some(at)) => id.get(..at).unwrap_or(id),
        _ => id,
    }
    .trim()
}

/// `stripClaudeBackendDecoration`: a Bedrock or Vertex prefix (`us.anthropic.`), version
/// (`-v1:0`) and `@` revision go, as upstream's regular expressions remove them.
pub(crate) fn strip_backend_decoration(id: &str) -> &str {
    let mut id = id;
    if let Some(rest) = id.strip_prefix("anthropic.") {
        id = rest;
    } else if let Some((region, rest)) = id.split_once('.')
        && !region.is_empty()
        && region.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
        && let Some(rest) = rest.strip_prefix("anthropic.")
    {
        id = rest;
    }
    if let Some(at) = id.rfind("-v") {
        let version = id.get(at + 2..).unwrap_or_default();
        let (major, minor) = version.split_once(':').unwrap_or((version, "1"));
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if digits(major) && digits(minor) {
            id = id.get(..at).unwrap_or(id);
        }
    }
    match id.rfind('@') {
        Some(at) => id.get(..at).unwrap_or(id),
        None => id,
    }
}

/// `id.replace(/-\d{8}$/, "")`: a trailing release date goes.
pub(crate) fn strip_date_suffix(id: &str) -> &str {
    match id
        .len()
        .checked_sub(9)
        .and_then(|at| Some((at, id.get(at..)?)))
    {
        Some((at, tail))
            if tail.starts_with('-') && tail.bytes().skip(1).all(|b| b.is_ascii_digit()) =>
        {
            id.get(..at).unwrap_or(id)
        }
        _ => id,
    }
}

/// The models Claude Code reports. A family's row (`opus`) lists the release it routes to,
/// under that release's own ID, with the family's name as an alias. The `default` row marks
/// the release a new thread gets.
pub(crate) fn reported_models(reported: &[Value]) -> Vec<Value> {
    // The ID a row runs: a Claude release without its window, date and Bedrock or Vertex
    // decoration, and any other model as the gateway names it.
    let release = |resolved: &str| {
        let id = strip_context_window_suffix(resolved);
        let bare = strip_date_suffix(strip_backend_decoration(id));
        let id = if bare.starts_with("claude-") {
            bare
        } else {
            id
        };
        id.to_owned()
    };
    let mut out: Vec<Value> = Vec::new();
    for info in reported {
        let value = info["value"].as_str().unwrap_or("").trim();
        if value.is_empty() || value == "default" {
            continue;
        }
        let resolved = info["resolvedModel"].as_str().unwrap_or("").trim();
        let alias = Some(strip_context_window_suffix(value).to_lowercase())
            .filter(|name| FAMILY_ALIASES.contains(&name.as_str()) && !resolved.is_empty());
        let slug = match &alias {
            Some(_) => release(resolved),
            None => value.to_owned(),
        };
        if let Some(listed) = out.iter_mut().find(|m| m["slug"] == slug.as_str()) {
            if let (Some(alias), Some(aliases)) = (alias, listed["aliases"].as_array_mut())
                && !aliases.contains(&json!(alias))
            {
                aliases.push(json!(alias));
            }
            continue;
        }
        let name = match &alias {
            Some(_) => slug.as_str(),
            None => info["displayName"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(value),
        };
        let mut descriptors = Vec::new();
        let efforts: Vec<Value> = info["supportedEffortLevels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|_| info["supportsEffort"] == true)
            .filter_map(Value::as_str)
            .map(
                |level| json!({"id": level, "label": conn_provider::manifest::effort_label(level)}),
            )
            .collect();
        if !efforts.is_empty() {
            descriptors.push(
                json!({"id": "effort", "label": "Reasoning", "type": "select",
                "options": efforts}),
            );
        }
        if info["supportsFastMode"] == true {
            descriptors.push(json!({"id": "fastMode", "label": "Fast Mode", "type": "boolean"}));
        }
        out.push(json!({"slug": slug, "name": name, "isCustom": false,
            "aliases": alias.into_iter().collect::<Vec<_>>(),
            "capabilities": {"optionDescriptors": descriptors}}));
    }
    let default = reported
        .iter()
        .find(|info| info["value"] == "default")
        .and_then(|info| info["resolvedModel"].as_str())
        .map(release);
    if let Some(default) = default
        && let Some(row) = out.iter_mut().find(|m| m["slug"] == default.as_str())
    {
        row["isDefault"] = json!(true);
    }
    out
}

/// Completes the instance's models once the Hub's are listed: Claude's own effort choices,
/// then the effort caps of its settings.
pub(crate) fn finish_models(mut models: Vec<Value>, caps: &[EffortCap]) -> Vec<Value> {
    for model in &mut models {
        if model["isCustom"] != true {
            add_effort_choices(model);
        }
    }
    cap_effort(models, caps)
}

/// `default` leaves the effort to Claude Code. Every Claude model with `xhigh` also has
/// Ultrathink, which goes in the prompt, and the Ultracode toggle.
fn add_effort_choices(model: &mut Value) {
    let claude = model["slug"]
        .as_str()
        .is_some_and(crate::catalog::is_claude_model);
    let Some(descriptors) = model
        .pointer_mut("/capabilities/optionDescriptors")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let Some(at) = descriptors
        .iter()
        .position(|d| d["id"] == "effort" && d["type"] == "select")
    else {
        return;
    };
    let Some(effort) = descriptors.get_mut(at) else {
        return;
    };
    let Some(options) = effort.get_mut("options").and_then(Value::as_array_mut) else {
        return;
    };
    let ultra = claude && options.iter().any(|o| o["id"] == "xhigh");
    options.insert(
        0,
        json!({"id": "default", "label": "Default", "isDefault": true}),
    );
    if ultra {
        options.push(json!({"id": "ultrathink", "label": "Ultrathink"}));
        effort["promptInjectedValues"] = json!(["ultrathink"]);
        descriptors.insert(
            at + 1,
            json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"}),
        );
    }
}

/// What one refresh needs from the outside: the version run and the host call.
#[derive(Debug)]
pub struct ProbeInput<'a> {
    pub instance_id: &'a str,
    pub settings: &'a StatusSettings,
    /// The server's environment (`login_env::child_env`).
    pub host_env: Vec<(String, String)>,
    /// `env.CLAUDE_CODE_ENTRYPOINT` from Claude's user or managed settings.
    pub settings_entrypoint: Option<String>,
    /// `ANTHROPIC_BASE_URL` from Claude's user or managed settings.
    pub settings_base_url: Option<String>,
    /// The folder probes run in (upstream: its state folder).
    pub cwd: Option<PathBuf>,
    pub checked_at: String,
}

/// `checkClaudeProviderStatus`: the entry and the settings' effort caps. `capabilities` runs
/// the host probe with the option object.
pub async fn check<F, Fut>(input: ProbeInput<'_>, capabilities: F) -> (Value, Vec<EffortCap>)
where
    F: FnOnce(Value, Value, Duration) -> Fut,
    Fut: std::future::Future<Output = Result<Value, String>>,
{
    let settings = input.settings;
    let env = process_environment(settings, input.host_env, input.settings_entrypoint);
    let home = settings.resolved_home(&env);
    let group_key = format!("claude:home:{}", home.to_string_lossy());
    let entry = |reported, slash_commands, probe| {
        build_entry(
            input.instance_id,
            settings,
            &group_key,
            &input.checked_at,
            settings.custom_models.display(reported),
            slash_commands,
            probe,
        )
    };
    let unprobed = |probe| (entry(vec![], vec![], probe), vec![]);
    if !settings.enabled {
        return unprobed(Probe {
            installed: false,
            version: None,
            status: "warning",
            auth: unknown_auth(),
            message: Some("Claude is disabled in Conn settings.".into()),
            usage_limits: None,
        });
    }
    let probe_env = probe_environment(&env);
    let error = |installed: bool, version: Option<String>, message: &str| Probe {
        installed,
        version,
        status: "error",
        auth: unknown_auth(),
        message: Some(message.to_owned()),
        usage_limits: None,
    };
    let version = spawn_and_collect(
        &settings.binary_path,
        &["--version"],
        &probe_env,
        input.cwd.as_deref(),
        probe_timeout(VERSION_TIMEOUT, &env),
    )
    .await;
    let result = match version {
        Err(CommandError::NotFound) => {
            return unprobed(error(
                false,
                None,
                "Claude Agent CLI (`claude`) was not found on PATH.",
            ));
        }
        Err(CommandError::Failed(_)) => {
            return unprobed(error(
                true,
                None,
                "Failed to execute Claude Agent CLI health check.",
            ));
        }
        Ok(None) => {
            return unprobed(error(
                true,
                None,
                "Claude Agent CLI is installed but failed to run. Timed out while running command.",
            ));
        }
        Ok(Some(result)) => result,
    };
    let version = parse_version(&result);
    if result.code != 0 {
        return unprobed(error(
            true,
            version,
            "Claude Agent CLI is installed but failed to run.",
        ));
    }

    // `buildClaudeCapabilitiesProbeQueryOptions`.
    let mut sdk_env: Map<String, Value> = probe_env
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    sdk_env.insert("ENABLE_CLAUDEAI_MCP_SERVERS".into(), json!("false"));
    sdk_env.remove("FORCE_CODE_TERMINAL");
    sdk_env.insert("CLAUDE_CODE_AUTO_CONNECT_IDE".into(), json!("0"));
    sdk_env.insert("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".into(), json!("1"));
    let mut options = Map::new();
    options.insert("persistSession".into(), json!(false));
    options.insert(
        "pathToClaudeCodeExecutable".into(),
        json!(settings.binary_path),
    );
    options.insert("settingSources".into(), json!(["user", "project", "local"]));
    options.insert("settings".into(), json!({"disableAllHooks": true}));
    options.insert("allowedTools".into(), json!([]));
    options.insert("mcpServers".into(), json!({}));
    if !managed_mcp_config() {
        options.insert("strictMcpConfig".into(), json!(true));
    }
    options.insert("env".into(), Value::Object(sdk_env));
    if let Some(cwd) = &input.cwd {
        options.insert("cwd".into(), json!(cwd.to_string_lossy()));
    }
    let timeout = probe_timeout(CAPABILITIES_TIMEOUT, &env);
    let extra = json!({
        "includeStatus": true,
        "unsetEnv": ["FORCE_CODE_TERMINAL"],
        "timeoutMs": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        "graceMs": hub_grace_ms(&env, input.settings_base_url.as_deref()),
        "spawnThroughEnv": cfg!(target_os = "linux") && env_supports_chdir(),
    });
    let answer = capabilities(Value::Object(options), extra, timeout + HOST_CALL_SLACK).await;
    let commands = |caps: Option<&Capabilities>| {
        let mut list = vec![compact_command()];
        if let Some(caps) = caps {
            list.extend(caps.slash_commands.iter().cloned());
        }
        dedupe_commands(list)
    };
    let caps = answer.as_ref().ok().map(Capabilities::from_host);
    let models = caps
        .as_ref()
        .map(|caps| reported_models(&caps.models))
        .unwrap_or_default();
    let Some(caps) = caps else {
        let message = match &answer {
            Err(e) if e.contains("timeout") => format!(
                "Timed out after {}s while checking Claude account status.",
                timeout.as_secs()
            ),
            _ => "Claude Agent CLI failed while checking account status.".to_owned(),
        };
        let probe = Probe {
            installed: true,
            version,
            status: "warning",
            auth: unknown_auth(),
            message: Some(message),
            usage_limits: None,
        };
        return (entry(models, commands(None), probe), vec![]);
    };
    let effort_caps = resolve_cap_models(caps.effort_caps.clone(), &models);
    let base_url = input
        .settings_base_url
        .clone()
        .or_else(|| get(&env, "ANTHROPIC_BASE_URL").map(str::to_owned));
    let endpoint = custom_endpoint(base_url.as_deref());
    if endpoint.is_none() && !caps.authenticated() {
        // Upstream reads `CLAUDE_CONFIG_DIR` from the Claude environment; with one it names the
        // folder and the cwd (`claudeSignedOutMessage`, JSON-quoted paths).
        let message = match get(&env, "CLAUDE_CONFIG_DIR") {
            None => "Claude Code is not authenticated. Run `claude auth login` and try again."
                .to_owned(),
            Some(config_dir) => {
                let cwd = input
                    .cwd
                    .clone()
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                format!(
                    "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine from {}, with CLAUDE_CONFIG_DIR set to {}, then start a new thread. For API-key authentication, check this instance's configured credentials.",
                    json!(cwd.to_string_lossy()),
                    json!(config_dir)
                )
            }
        };
        let probe = Probe {
            installed: true,
            version,
            status: "error",
            auth: json!({"status": "unauthenticated"}),
            message: Some(message),
            usage_limits: None,
        };
        return (entry(models, commands(Some(&caps)), probe), effort_caps);
    }
    let mut auth = json!({"status": "authenticated"});
    if let Some(email) = caps.email.as_deref().filter(|e| !e.is_empty()) {
        auth["email"] = json!(email);
    }
    let metadata = if caps.api_provider.as_deref() == Some("bedrock") {
        auth_metadata(&caps).map(|(t, l)| json!({"type": t, "label": l}))
    } else if let Some(origin) = &endpoint {
        let mut m = json!({"type": "customEndpoint", "label": "Custom API endpoint"});
        if !origin.is_empty() {
            m["endpoint"] = json!(origin);
        }
        Some(m)
    } else {
        auth_metadata(&caps).map(|(t, l)| json!({"type": t, "label": l}))
    };
    if let Some(Value::Object(fields)) = metadata {
        for (k, v) in fields {
            auth[k] = v;
        }
    }
    let usage_at = caps
        .usage_checked_at
        .clone()
        .unwrap_or_else(|| input.checked_at.clone());
    let limits = match &caps.usage {
        None => usage_limits(None, &input.checked_at),
        Some(usage) => usage_limits(Some(usage), &usage_at),
    };
    let probe = Probe {
        installed: true,
        version,
        status: "ready",
        auth,
        message: None,
        usage_limits: Some(limits),
    };
    (entry(models, commands(Some(&caps)), probe), effort_caps)
}

/// `customClaudeApiEndpointHost`, giving the origin upstream shows as the endpoint.
fn custom_endpoint(base_url: Option<&str>) -> Option<String> {
    let url = base_url?.trim();
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_lowercase();
    if host.is_empty() || host == "api.anthropic.com" {
        return None;
    }
    Some(format!(
        "{scheme}://{}",
        authority.rsplit('@').next().unwrap_or("").to_lowercase()
    ))
}

/// `claudeGatewayDiscoveryGraceMs`.
fn hub_grace_ms(env: &[(String, String)], settings_base_url: Option<&str>) -> u64 {
    let enabled = get(env, "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY")
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if enabled.is_empty() || enabled == "0" || enabled == "false" {
        return 0;
    }
    let base = settings_base_url.or_else(|| get(env, "ANTHROPIC_BASE_URL"));
    if base.is_none_or(|b| b.trim().is_empty()) {
        return 0;
    }
    get(env, "CLAUDE_CODE_GATEWAY_MODEL_DISCOVERY_TIMEOUT_MS")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or(3_000, |v| v as u64)
}

/// `hasClaudeManagedMcpConfig`.
pub(crate) fn managed_mcp_config() -> bool {
    let path = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-mcp.json"
    } else {
        "/etc/claude-code/managed-mcp.json"
    };
    std::path::Path::new(path).exists()
}

/// `supportsEnvChdir`: `/usr/bin/env -C / -- /bin/sh -c :` succeeds.
fn env_supports_chdir() -> bool {
    let mut command = std::process::Command::new("/usr/bin/env");
    command
        .args(["-C", "/", "--", "/bin/sh", "-c", ":"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for key in conn_support::login_env::SCRUBBED_SERVER_ENV {
        command.env_remove(key);
    }
    command.status().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_provider::manifest::resolve_family;

    #[test]
    fn versions_compare_as_upstream_semver() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("2.1.293", "2.1.280"), Greater);
        assert_eq!(compare_versions("2.1", "2.1.0"), Equal);
        assert_eq!(compare_versions("2.1.0-beta", "2.1.0"), Less);
        assert_eq!(compare_versions("2.1.0-beta.2", "2.1.0-beta.10"), Less);
        assert_eq!(compare_versions("v2.0.0", "1.9.9"), Greater);
    }

    #[test]
    fn the_version_is_the_first_triple_of_a_good_run() {
        let out = |stdout: &str, code| CommandOutput {
            stdout: stdout.into(),
            stderr: String::new(),
            code,
        };
        assert_eq!(
            parse_version(&out("2.1.293 (Claude Code)\n", 0)),
            Some("2.1.293".into())
        );
        assert_eq!(
            parse_version(&out("claude v2.1.5", 0)),
            Some("2.1.5".into())
        );
        assert_eq!(parse_version(&out("2.1.293", 1)), None);
        // As `/\bv?(\d+\.\d+\.\d+)\b/` in JavaScript.
        assert_eq!(parse_version(&out("1.2.3.4", 0)), Some("1.2.3".into()));
        assert_eq!(parse_version(&out("x2.1.3", 0)), None);
        assert_eq!(parse_version(&out("v2.1.3a", 0)), None);
    }

    /// What Claude Code 2.1.355 answers: one row per family, its newest release.
    fn cli_report() -> Vec<Value> {
        let row = |value: &str, resolved: &str, fast: bool| {
            json!({"value": value, "resolvedModel": resolved, "displayName": value,
                "supportsEffort": true, "supportsFastMode": fast,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]})
        };
        vec![
            row("default", "claude-opus-5-6[1m]", true),
            row("opus", "claude-opus-5-6[1m]", true),
            row("sonnet", "claude-sonnet-5-6", false),
            json!({"value": "gateway-model", "displayName": "Gateway", "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh"]}),
        ]
    }

    fn slugs(models: &[Value]) -> Vec<&str> {
        models.iter().map(|m| m["slug"].as_str().unwrap()).collect()
    }

    /// A server that never received a catalog: the CLI's report is the list.
    #[test]
    fn reported_models_run_under_their_release() {
        let models = finish_models(reported_models(&cli_report()), &[]);
        assert_eq!(
            slugs(&models),
            ["claude-opus-5-6", "claude-sonnet-5-6", "gateway-model"]
        );
        assert_eq!(models[0]["aliases"], json!(["opus"]));
        assert_eq!(models[0]["isDefault"], true);
        let options = |at: usize| -> Vec<&str> {
            models[at]["capabilities"]["optionDescriptors"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["id"].as_str().unwrap())
                .collect()
        };
        assert_eq!(options(0), ["effort", "ultracode", "fastMode"]);
        assert_eq!(options(1), ["effort", "ultracode"], "no reported Fast Mode");
        assert_eq!(options(2), ["effort"], "not a Claude model");
    }

    #[test]
    fn a_decorated_release_lists_once_under_its_own_id() {
        for resolved in [
            "claude-sonnet-4-6",
            "claude-sonnet-4-6[1m]",
            "claude-sonnet-4-6-20251114",
            "us.anthropic.claude-sonnet-4-6-v1:0",
            "anthropic.claude-sonnet-4-6@20251114",
        ] {
            let models = reported_models(&[
                json!({"value": "sonnet", "resolvedModel": resolved}),
                json!({"value": "sonnet[1m]", "resolvedModel": resolved}),
            ]);
            assert_eq!(slugs(&models), ["claude-sonnet-4-6"], "{resolved}");
        }
    }

    /// Upstream's "lists a modelPicker model that the family aliases resolve to" (#51120).
    #[test]
    fn a_hub_model_the_family_aliases_point_at_gets_its_own_row() {
        let row = |value: &str, resolved: &str| json!({"value": value, "resolvedModel": resolved, "displayName": resolved});
        let models = reported_models(&[
            row("opus", "codex-2/gpt-6.1-sol"),
            row("sonnet", "codex-2/gpt-6.1-sol"),
            row("codex-2/gpt-6-astra", "codex-2/gpt-6-astra"),
            row("haiku", "Gateway/Model[1m]"),
        ]);
        assert_eq!(
            slugs(&models),
            [
                "codex-2/gpt-6.1-sol",
                "codex-2/gpt-6-astra",
                "Gateway/Model"
            ]
        );
        assert_eq!(models[0]["aliases"], json!(["opus", "sonnet"]));
    }

    #[test]
    fn backend_decorations_strip_as_upstream_does() {
        assert_eq!(
            strip_backend_decoration("us.anthropic.claude-x-v2:0"),
            "claude-x"
        );
        assert_eq!(
            strip_backend_decoration("anthropic.claude-x-v1"),
            "claude-x"
        );
        assert_eq!(strip_backend_decoration("claude-x@2025"), "claude-x");
        assert_eq!(
            strip_backend_decoration("u1.anthropic.claude-x"),
            "u1.anthropic.claude-x"
        );
        assert_eq!(strip_backend_decoration("claude-x-v1:"), "claude-x-v1:");
        assert_eq!(strip_date_suffix("claude-x-20251114"), "claude-x");
        assert_eq!(strip_date_suffix("claude-x-2025111"), "claude-x-2025111");
        assert_eq!(strip_date_suffix("20251114"), "20251114");
    }

    #[test]
    fn auth_follows_claude_auth_status() {
        let mut caps = Capabilities {
            token_source: Some("none".into()),
            ..Capabilities::default()
        };
        assert!(!caps.authenticated());
        caps.api_key_source = Some("ANTHROPIC_API_KEY".into());
        assert!(caps.authenticated());
        let pro = Capabilities {
            subscription_type: Some("claude_pro_subscription".into()),
            ..Capabilities::default()
        };
        assert_eq!(
            auth_metadata(&pro),
            Some((
                "claude_pro_subscription".into(),
                "Claude Pro Subscription".into()
            ))
        );
    }

    #[test]
    fn usage_windows_follow_claude_usage_response_to_limits() {
        let usage = json!({"rate_limits_available": true, "rate_limits": {
            "seven_day": {"utilization": 120, "resets_at": "2026-11-20T00:00:00Z"},
            "five_hour": {"utilization": 12.5},
            "model_scoped": [{"display_name": "Opus 5.5", "utilization": 3, "resets_at": null}],
        }});
        let limits = usage_limits(Some(&usage), "2026-11-14T00:00:00.000Z");
        let ids: Vec<&str> = limits["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["five_hour", "seven_day", "seven_day_opus_5_5"]);
        assert_eq!(limits["windows"][1]["usedPercent"], json!(100.0));
        assert_eq!(
            usage_limits(Some(&json!({"rate_limits_available": false})), "t")["unavailable"],
            json!({"reason": "unsupported"})
        );
    }

    /// The entry a client gets for the custom `claudeReview` instance: [`check`] against a stub
    /// `claude`, the Hub's catalog, then [`finish_models`]. `settings` is what the host read
    /// from Claude's settings (`None`: a failed host call).
    #[cfg(unix)]
    async fn probe_with(settings: Option<Value>) -> Value {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "conn-claude-status-caps-{}",
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("claude");
        std::fs::write(&program, "#!/bin/sh\necho '9.0.0 (Claude Code)'\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let status_settings = StatusSettings {
            binary_path: program.to_string_lossy().into_owned(),
            home_path: "/claude-review-home".into(),
            display_name: Some("Claude Review".into()),
            custom_models: crate::catalog::CustomModels::parse(&json!([
                {"slug": "max-only", "name": "Max Only", "capabilities": {"optionDescriptors": [
                    {"id": "effort", "label": "Reasoning", "type": "select",
                        "options": [{"id": "max", "label": "Max", "isDefault": true}]},
                    {"id": "fastMode", "label": "Fast Mode", "type": "boolean"}]}}])),
            ..StatusSettings::default()
        };
        let input = ProbeInput {
            instance_id: "claudeReview",
            settings: &status_settings,
            host_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            settings_entrypoint: None,
            settings_base_url: None,
            cwd: Some(root.clone()),
            checked_at: "2026-12-15T00:00:00.000Z".into(),
        };
        let answer = settings.map(|settings| {
            json!({
                "account": {"email": "dev@example.com", "tokenSource": "claude.ai",
                    "subscriptionType": "max"},
                "commands": [], "models": cli_report(), "settings": settings,
            })
        });
        let (entry, caps) = check(input, |_, _, _| async move {
            answer.ok_or_else(|| "host failed".to_owned())
        })
        .await;
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(entry["instanceId"], "claudeReview", "{entry}");
        assert_eq!(entry["displayName"], "Claude Review", "{entry}");
        let mut entry = crate::catalog::tests::hub().classify(entry);
        let models = entry["models"].as_array().unwrap().clone();
        entry["models"] = Value::Array(finish_models(models, &caps));
        entry
    }

    /// The ranked effort choices of `slug`.
    fn ranked(entry: &Value, slug: &str) -> Vec<String> {
        let models = entry["models"].as_array().unwrap();
        let model = crate::catalog::catalog_model(models, slug)
            .unwrap_or_else(|| panic!("{slug} missing from {entry}"));
        model["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["id"] == "effort")
            .flat_map(|d| d["options"].as_array().unwrap())
            .filter_map(|o| o["id"].as_str())
            .filter(|level| EFFORT_LEVELS.contains(level))
            .map(str::to_owned)
            .collect()
    }

    fn global(level: Value) -> Value {
        json!({"sources": [{"settings": {"maxEffortLevel": level, "modelSettings": {}}}]})
    }

    /// The Hub offers Opus 5.5, Claude Code reports 5.6: `opus` keeps to the Hub's version.
    #[cfg(unix)]
    #[tokio::test]
    async fn model_family_claude_keeps_to_the_hubs_version() {
        let entry = probe_with(Some(json!({"sources": []}))).await;
        assert_eq!(entry["status"], "ready", "{entry}");
        assert!(entry.get("message").is_none(), "no version advice: {entry}");
        // The CLI reports only 5.6, which is newer than the Hub's 5.5.
        assert!(resolve_family(&entry, "opus").is_err());
        let models = entry["models"].as_array().unwrap();
        assert!(crate::catalog::catalog_model(models, "opus").is_none());
        for exact in ["claude-opus-5-5", "claude-opus-5-6"] {
            assert_eq!(resolve_family(&entry, exact), Ok(exact));
            assert!(crate::catalog::catalog_model(models, exact).is_some());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn every_applicable_ceiling_holds() {
        let capped = probe_with(Some(json!({"sources": [
            {"settings": {"maxEffortLevel": "xhigh", "modelSettings": {}}},
            {"settings": {"modelSettings": {"Opus": {"maxEffortLevel": "high"}}}},
            {"settings": {"maxEffortLevel": "max",
                "modelSettings": {"claude-sonnet-5-6": {"maxEffortLevel": "max"}}}},
        ]})))
        .await;
        // `Opus` is the 5.6 Claude Code runs for it, not the Hub's 5.5.
        assert_eq!(
            ranked(&capped, "claude-opus-5-6"),
            ["low", "medium", "high"]
        );
        assert_eq!(
            ranked(&capped, "claude-opus-5-5"),
            ["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            ranked(&capped, "claude-sonnet-5-6"),
            ["low", "medium", "high", "xhigh"]
        );
        let lower = probe_with(Some(global(json!("medium")))).await;
        for slug in ["claude-opus-5-5", "claude-opus-5-6", "gateway-model"] {
            assert_eq!(ranked(&lower, slug), ["low", "medium"], "{slug}");
        }
        // A select the ceiling empties would accept anything, so the model offers no effort.
        let models = lower["models"].as_array().unwrap();
        let custom = crate::catalog::catalog_model(models, "max-only").unwrap();
        assert_eq!(
            custom["capabilities"]["optionDescriptors"],
            json!([{"id": "fastMode", "label": "Fast Mode", "type": "boolean"}])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn without_a_recognized_cap_the_models_are_unchanged() {
        let uncapped = probe_with(Some(json!({"sources": []}))).await;
        for settings in [
            json!(null),
            json!({"effective": {"maxEffortLevel": "max", "modelSettings": {}}}),
            global(json!("turbo")),
            global(json!("ultracode")),
            global(json!("HIGH")),
            global(json!(2)),
            json!({"sources": [{"settings": {"modelSettings": {
                "claude-opus-5-5": {"maxEffortLevel": "bogus"},
                "claude-nothing": {"maxEffortLevel": "low"}}}}]}),
            json!({"sources": "high"}),
        ] {
            let entry = probe_with(Some(settings.clone())).await;
            assert_eq!(entry["models"], uncapped["models"], "{settings}");
        }
        // Claude Code did not answer: the Hub's models are still listed.
        let failed = probe_with(None).await;
        assert_eq!(failed["status"], "warning");
        assert_eq!(
            ranked(&failed, "claude-opus-5-5"),
            ["low", "medium", "high", "xhigh", "max"]
        );
    }
}
