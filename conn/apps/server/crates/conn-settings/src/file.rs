//! `settings.json` as upstream's `loadSettingsFromDisk` reads it (`apps/server/src/serverSettings.ts`):
//! lenient JSON, the persisted-only values, the legacy fields decoded apart, and the legacy
//! provider map moved to provider instances.

use std::{fs, io, path::Path};

use serde_json::{Map, Value, json};

use conn_contract::ServerSettings;

use super::ensure_object;
use super::generated::{DEFAULT_DISABLED_DRIVERS, NULL_RULES};

/// The file as read.
pub(super) struct Decoded {
    /// The document to keep: the file's own keys, all source control hosts included, with the
    /// persisted-only values decoded and the legacy provider map moved. For an untrusted file,
    /// Upstream's conservative defaults (with the provider choices that could still be read) instead.
    pub doc: Map<String, Value>,
    /// The legacy provider map was moved or retired settings were dropped: write `doc` back.
    pub migrated: bool,
    /// The store names of secrets only a dropped setting named: remove them after the write.
    pub retired_secrets: Vec<String>,
    /// Why the file cannot be trusted. Then nothing may write it until the user repairs it.
    pub failure: Option<String>,
    /// A read failure may pass by itself, so the next
    /// load tries again: upstream keeps a failed load for no time.
    pub retryable: bool,
}

/// Whole numbers upstream holds exactly (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Reads and decodes `path`. Only reads: the caller decides what to write. Blocking.
pub(super) fn decode(path: &Path) -> Decoded {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Decoded {
                doc: Map::new(),
                migrated: false,
                retired_secrets: Vec::new(),
                failure: None,
                retryable: false,
            };
        }
        Err(error) => return untrusted(error.to_string(), None).retry(),
    };
    let mut doc = match parse_lenient(&raw) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return untrusted("the settings are not an object".into(), None),
        Err(error) => return untrusted(error, None),
    };
    // `LegacyProviderSettingsJson`: decoded apart, so a readable opt-out holds even when an
    // unrelated field does not decode.
    let legacy = legacy_providers(&doc);
    // Before the check: a retired setting is dropped whatever it holds.
    let retired = super::secrets::drop_device_settings(&mut doc);
    normalize_persisted(&mut doc);
    let checked = check(&doc);
    if checked.is_ok() {
        fold_legacy_project_maps(&mut doc);
    }
    match (checked, legacy) {
        (Ok(()), Ok(None)) => Decoded {
            doc,
            migrated: retired.is_some(),
            retired_secrets: retired.unwrap_or_default(),
            failure: None,
            retryable: false,
        },
        (Ok(()), Ok(Some(providers))) => {
            doc.remove("providers");
            migrate_legacy_providers(&mut doc, providers);
            Decoded {
                doc,
                migrated: true,
                retired_secrets: retired.unwrap_or_default(),
                failure: None,
                retryable: false,
            }
        }
        (Err(error), legacy) => untrusted(error, legacy.ok().flatten()),
        (Ok(()), Err(error)) => untrusted(error, None),
    }
}

impl Decoded {
    fn retry(mut self) -> Self {
        self.retryable = true;
        self
    }
}

fn untrusted(failure: String, legacy: Option<Map<String, Value>>) -> Decoded {
    let mut doc = Map::new();
    // The file may hold an opt-out this server cannot read; never resume threads on a guess.
    doc.insert("continueThreadsAfterServerUpdate".into(), json!(false));
    doc.insert("usageHistoryRetentionDays".into(), json!("unlimited"));
    if let Some(providers) = legacy {
        migrate_legacy_providers(&mut doc, providers);
    }
    Decoded {
        doc,
        migrated: false,
        retired_secrets: Vec::new(),
        failure: Some(failure),
        retryable: false,
    }
}

/// `fromLenientJson` (`packages/shared/src/schemaJson.ts`): JSON with `//` and `/* */`
/// comments and trailing commas outside strings.
pub(super) fn parse_lenient(input: &str) -> Result<Value, String> {
    let without_comments = strip_comments(input);
    let stripped = strip_trailing_commas(&without_comments);
    serde_json::from_str(&stripped).map_err(|error| error.to_string())
}

/// Copies a string literal that starts at `chars[start]` (a `"`); returns the index after it.
fn copy_string(chars: &[char], start: usize, out: &mut String) -> usize {
    out.push('"');
    let mut index = start + 1;
    while let Some(&c) = chars.get(index) {
        out.push(c);
        index += 1;
        match c {
            '\\' => {
                if let Some(&escaped) = chars.get(index) {
                    out.push(escaped);
                    index += 1;
                }
            }
            '"' => break,
            _ => {}
        }
    }
    index
}

/// Each comment becomes one space, so the tokens around it stay apart.
fn strip_comments(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while let Some(&c) = chars.get(index) {
        let next = chars.get(index + 1).copied();
        if c == '"' {
            index = copy_string(&chars, index, &mut out);
        } else if c == '/' && next == Some('/') {
            while chars.get(index).is_some_and(|&c| c != '\n' && c != '\r') {
                index += 1;
            }
            out.push(' ');
        } else if c == '/' && next == Some('*') {
            let end = (index + 2..chars.len().saturating_sub(1))
                .find(|&i| chars.get(i) == Some(&'*') && chars.get(i + 1) == Some(&'/'));
            match end {
                Some(end) => {
                    index = end + 2;
                    out.push(' ');
                }
                // An open block comment is left as it is; the JSON then fails to parse.
                None => {
                    out.push(c);
                    index += 1;
                }
            }
        } else {
            out.push(c);
            index += 1;
        }
    }
    out
}

/// A comma followed only by whitespace and a closing bracket is dropped.
fn strip_trailing_commas(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while let Some(&c) = chars.get(index) {
        if c == '"' {
            index = copy_string(&chars, index, &mut out);
            continue;
        }
        if c == ',' {
            let after = chars
                .get(index + 1..)
                .unwrap_or_default()
                .iter()
                .copied()
                .find(|c| !c.is_whitespace());
            if matches!(after, Some('}' | ']')) {
                index += 1;
                continue;
            }
        }
        out.push(c);
        index += 1;
    }
    out
}

/// `LegacyProviderSettingsJson`: `providers`, `bitbucket` and `github` are objects when
/// present. Returns the legacy provider map.
fn legacy_providers(doc: &Map<String, Value>) -> Result<Option<Map<String, Value>>, String> {
    for key in ["providers", "bitbucket", "github"] {
        if doc.get(key).is_some_and(|value| !value.is_object()) {
            return Err(format!("the legacy `{key}` setting is not an object"));
        }
    }
    Ok(doc.get("providers").and_then(Value::as_object).cloned())
}

/// `foldLegacyProjectSettings` for the settings file's legacy per-project maps: each value
/// moves into its project's `projectSettingsOverrides` entry unless the entry sets that key,
/// so a save that regenerates the maps keeps it. A `null` script override is a reset and
/// moves nothing. `projectSettingsFolded` stays for upstream, which also folds its project rows.
fn fold_legacy_project_maps(doc: &mut Map<String, Value>) {
    if doc.get("projectSettingsFolded") == Some(&json!(true)) {
        return;
    }
    let mut entries = doc
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    for (map, key) in super::LEGACY_PROJECT_MAPS {
        let Some(Value::Object(legacy)) = doc.get(*map) else {
            continue;
        };
        for (project, value) in legacy {
            if value.is_null() {
                continue;
            }
            let Value::Object(entry) = entries.entry(project.clone()).or_insert_with(|| json!({}))
            else {
                continue;
            };
            if !entry.contains_key(*key) {
                entry.insert((*key).to_owned(), value.clone());
                changed = true;
            }
        }
    }
    if changed {
        doc.insert("projectSettingsOverrides".into(), Value::Object(entries));
    }
}

/// JSON has one number type: `30.0` is the whole number 30 to upstream, but not to the generated
/// `i64` decoder. Whole numbers upstream holds exactly (`Number.isSafeInteger`) become integers.
pub(super) fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(number) if number.is_f64() => {
            if let Some(whole) = number
                .as_f64()
                .filter(|n| n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER)
            {
                // Exact: a whole number within the safe range converts without loss.
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "checked whole and in range"
                )]
                let whole = whole as i64;
                *value = json!(whole);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(fields) => fields.values_mut().for_each(normalize_numbers),
        _ => {}
    }
}

/// `PersistedServerSettings`: the retired `token` streaming mode reads as `paragraph`, for
/// the machine and for each project, and whole numbers are integers.
fn normalize_persisted(doc: &mut Map<String, Value>) {
    doc.values_mut().for_each(normalize_numbers);
    fn retire_token(settings: &mut Map<String, Value>) {
        if settings.get("responseStreamingMode") == Some(&json!("token")) {
            settings.insert("responseStreamingMode".into(), json!("paragraph"));
        }
    }
    retire_token(doc);
    // `hiddenThreadTags`: entries that are not text drop alone.
    if let Some(Value::Array(tags)) = doc.get_mut("hiddenThreadTags") {
        tags.retain(Value::is_string);
    }
    if let Some(Value::Object(projects)) = doc.get_mut("projectSettingsOverrides") {
        for overrides in projects.values_mut() {
            if let Value::Object(overrides) = overrides {
                retire_token(overrides);
            }
        }
    }
}

/// Whether the whole document decodes as `ServerSettings`, hosts this server does not serve
/// included, with the checks the generated decoder does not make.
pub(super) fn check(doc: &Map<String, Value>) -> Result<(), String> {
    check_refinements(doc)?;
    let doc = Value::Object(doc.clone());
    check_nulls(&doc, null_rules(), "")?;
    conn_contract::from_json::<ServerSettings>(doc)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// [`NULL_RULES`], parsed once.
fn null_rules() -> &'static Value {
    static RULES: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    RULES.get_or_init(|| serde_json::from_str(NULL_RULES).unwrap_or(Value::Null))
}

/// Refuses an explicit `null` where upstream's persisted schema takes none, at any depth
/// ([`NULL_RULES`]); serde would read it as absent. A key the schema does not know is
/// ignored, as upstream ignores excess keys, and so is a field of another branch of a tagged union.
fn check_nulls(value: &Value, rule: &Value, path: &str) -> Result<(), String> {
    let visit = |value: &Value, rule: &Value, at: String| -> Result<(), String> {
        if value.is_null() {
            return if rule.get("n").is_some() {
                Ok(())
            } else {
                Err(format!("`{at}` may not be null"))
            };
        }
        check_nulls(value, rule, &at)
    };
    match value {
        Value::Object(fields) => {
            // A tagged union: only the branch the tag names counts.
            let rule = rule
                .get("d")
                .and_then(Value::as_str)
                .and_then(|tag| fields.get(tag)?.as_str())
                .and_then(|tag| rule.get("b")?.get(tag))
                .unwrap_or(rule);
            for (key, field) in fields {
                let known = rule
                    .get("f")
                    .and_then(|fields| fields.get(key))
                    .or_else(|| rule.get("v"));
                if let Some(known) = known {
                    let at = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    visit(field, known, at)?;
                }
            }
        }
        Value::Array(items) => {
            if let Some(known) = rule.get("i") {
                for (index, item) in items.iter().enumerate() {
                    visit(item, known, format!("{path}[{index}]"))?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Checks the generated decoder does not make: `usageHistoryRetentionDays` is a positive
/// safe integer or `"unlimited"` (`UsageHistoryRetentionDays`,
/// `packages/contracts/src/settings.ts`).
pub(super) fn check_refinements(settings: &Map<String, Value>) -> Result<(), String> {
    check_auto_settle_days(settings)?;
    if let Some(Value::Object(projects)) = settings.get("projectSettingsOverrides") {
        for entry in projects.values().filter_map(Value::as_object) {
            check_auto_settle_days(entry)?;
        }
    }
    match settings.get("usageHistoryRetentionDays") {
        None => Ok(()),
        Some(Value::String(days)) if days == "unlimited" => Ok(()),
        Some(Value::Number(days))
            if days.as_f64().is_some_and(|days| {
                days > 0.0 && days.fract() == 0.0 && days <= MAX_SAFE_INTEGER
            }) =>
        {
            Ok(())
        }
        Some(other) => Err(format!(
            "usageHistoryRetentionDays must be a positive whole number or \"unlimited\", not {other}"
        )),
    }
}

/// `SidebarAutoSettleAfterDays`: 1 to 90 days, or `null` for off.
fn check_auto_settle_days(settings: &Map<String, Value>) -> Result<(), String> {
    match settings.get("sidebarAutoSettleAfterDays") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Number(days)) if days.as_f64().is_some_and(|d| (1.0..=90.0).contains(&d)) => {
            Ok(())
        }
        Some(other) => Err(format!(
            "sidebarAutoSettleAfterDays must be between 1 and 90, not {other}"
        )),
    }
}

/// Each legacy entry whose key is a driver
/// becomes that driver's default instance, unless the settings name that instance already;
/// an entry that only restates the driver's default is dropped.
fn migrate_legacy_providers(settings: &mut Map<String, Value>, legacy: Map<String, Value>) {
    let named = settings.contains_key("providerInstances");
    let instances = ensure_object(
        settings
            .entry("providerInstances")
            .or_insert_with(|| json!({})),
    );
    for (driver, blob) in legacy {
        let Value::Object(mut config) = blob else {
            continue;
        };
        if !is_slug(&driver) || instances.contains_key(&driver) {
            continue;
        }
        let enabled = config
            .remove("enabled")
            .and_then(|enabled| enabled.as_bool());
        let driver_default = !DEFAULT_DISABLED_DRIVERS.contains(&driver.as_str());
        if config.is_empty() && enabled.is_none_or(|enabled| enabled == driver_default) {
            continue;
        }
        let mut instance = Map::new();
        instance.insert("driver".into(), json!(driver));
        if let Some(enabled) = enabled {
            instance.insert("enabled".into(), json!(enabled));
        }
        instance.insert("config".into(), Value::Object(config));
        instances.insert(driver, Value::Object(instance));
    }
    if !named && instances.is_empty() {
        settings.remove("providerInstances");
    }
}

/// `ProviderDriverKind`: a slug of at most 64 characters.
fn is_slug(value: &str) -> bool {
    let mut chars = value.chars();
    value.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `schemaJson.test.ts`: comments and trailing commas outside strings, never inside.
    #[test]
    fn lenient_json_drops_comments_and_trailing_commas_outside_strings() {
        let parsed = parse_lenient(
            "{\n  // a note\n  \"url\": \"http://x//y\", /* block */\n  \"list\": [1, 2,],\n  \"text\": \"a,}\",\n}",
        )
        .unwrap();
        assert_eq!(
            parsed,
            json!({"url": "http://x//y", "list": [1, 2], "text": "a,}"})
        );
        assert!(parse_lenient("{\"a\": 1 /* open").is_err());
    }

    /// The cases upstream's own `ServerSettings` decoder decoded (recorded once): the load
    /// takes exactly those upstream takes.
    #[test]
    fn the_load_agrees_with_upstream_on_persisted_nulls() {
        for (text, upstream_accepts) in super::super::generated::NULL_RULE_CASES {
            let Value::Object(mut doc) = serde_json::from_str(text).unwrap() else {
                panic!("{text}")
            };
            normalize_persisted(&mut doc);
            assert_eq!(
                check(&doc).is_ok(),
                *upstream_accepts,
                "{text}: {:?}",
                check(&doc)
            );
        }
    }

    #[test]
    fn whole_floats_become_integers_within_the_safe_range() {
        let mut value = json!({"a": 30.0, "b": [1.5, 2.0], "c": 1e300, "d": -4.0});
        normalize_numbers(&mut value);
        assert_eq!(value, json!({"a": 30, "b": [1.5, 2], "c": 1e300, "d": -4}));
    }

    /// `SidebarAutoSettleAfterDays`: 1 to 90, or `null` for off, at the top level and in a
    /// project's overrides; upstream's `ServerConfig` decoder refuses anything else.
    #[test]
    fn sidebar_auto_settle_days_stay_within_t3s_range() {
        let check = |value: Value| {
            let top = Map::from_iter([("sidebarAutoSettleAfterDays".to_owned(), value.clone())]);
            let project = json!({ "projectSettingsOverrides": { "p": { "sidebarAutoSettleAfterDays": value } } });
            let Value::Object(project) = project else {
                unreachable!()
            };
            let (top, project) = (check(&top).is_ok(), check(&project).is_ok());
            assert_eq!(top, project);
            top
        };
        for good in [json!(1), json!(90), json!(1.5), json!(null)] {
            assert!(check(good.clone()), "{good}");
        }
        for bad in [json!(0), json!(91), json!(-1)] {
            assert!(!check(bad.clone()), "{bad}");
        }
    }

    #[test]
    fn retention_is_a_positive_whole_number_or_unlimited() {
        let check = |value: Value| {
            let mut settings = Map::new();
            settings.insert("usageHistoryRetentionDays".into(), value);
            check_refinements(&settings).is_ok()
        };
        assert!(check(json!(30)));
        assert!(check(json!("unlimited")));
        assert!(check(json!(9_007_199_254_740_991_u64)));
        for bad in [
            json!(9_007_199_254_740_992_u64),
            json!(0),
            json!(-1),
            json!(1.5),
            json!("forever"),
            json!(null),
        ] {
            assert!(!check(bad.clone()), "{bad}");
        }
    }
}
