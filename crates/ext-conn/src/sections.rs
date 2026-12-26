//! The sections of a profile's settings document and the rules of each.
//!
//! Each section has its own version, so two devices that change different sections never conflict. A section is
//! `workspaces`, `appearance`, `attachedThreads`, `sidebarHiddenThreads`, `panels`, or `devices.<type>`, where `<type>`
//! names a kind of device such as `desktop` or `iphone`. The keys inside the document follow Conn's own stores, so they
//! stay camelCase.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use orbit_extension::{ProjectFacts, RegisteredPanel};
use serde_json::{Map, Value, json};

use crate::validation::{Lookup, Reference, Validator};

pub(crate) const WORKSPACES: &str = "workspaces";
pub(crate) const APPEARANCE: &str = "appearance";
/// The threads the profile has attached: the servers its devices connect to.
pub(crate) const ATTACHED_THREADS: &str = "attachedThreads";
/// The threads the profile's sidebars hide. A display choice only: it takes the form and limits of `attachedThreads`,
/// but it never attaches a thread or opens access.
pub(crate) const SIDEBAR_HIDDEN_THREADS: &str = "sidebarHiddenThreads";
/// The ordered panel list shared by the devices bound to the profile.
pub(crate) const PANELS: &str = "panels";

/// The sections that are one name each; the device sections are `devices.<type>`.
const NAMED: [&str; 5] = [
    WORKSPACES,
    APPEARANCE,
    ATTACHED_THREADS,
    SIDEBAR_HIDDEN_THREADS,
    PANELS,
];

const DEVICES: &str = "devices";
const DEVICE_PREFIX: &str = "devices.";

/// A profile holds at most this many device types, and a patch changes at most this many.
pub(crate) const MAX_DEVICE_TYPES: usize = 8;
const MAX_APPEARANCE_BYTES: usize = 512 * 1024;
const MAX_DEVICE_BYTES: usize = 64 * 1024;
const MAX_THREADS: usize = 500;
const MAX_THREADS_BYTES: usize = 64 * 1024;
const PANELS_SCHEMA: i64 = 2;
/// The `driver` of a panel row for one of Conn's former built-in panels. Patches refuse it, and the
/// `conn_drop_builtin_panels` migration removed the rows profiles stored before.
const LEGACY_DRIVER: &str = "builtin";
const MAX_PANELS: usize = 64;
const MAX_PANEL_TOOLS: usize = 32;
const MAX_PANELS_BYTES: usize = 128 * 1024;
/// The platforms a panel can declare. A panel that declares none, or only `desktop`, is desktop-only; `mobile` is an
/// opt-in that needs the numeric `orbitProjectId` of its source Project.
const PANEL_PLATFORMS: [&str; 2] = ["desktop", "mobile"];
const MOBILE: &str = "mobile";
const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;

/// The longest workspace picture Conn keeps (`WORKSPACE_IMAGE_MAX_CHARS`).
const IMAGE_MAX_CHARS: usize = 200_000;
const MAX_THEME_COLORS: usize = 80;
const MAX_CUSTOM_THEMES: usize = 50;
const MAX_DEVICE_VALUES: usize = 128;
const MAX_DEVICE_LIST_ITEMS: usize = 32;
const MAX_DEVICE_STRING_CHARS: usize = 512;

/// The settings of a new profile.
pub(crate) fn initial() -> Value {
    json!({ WORKSPACES: [] })
}

/// The device type of a `devices.<type>` section, or `None` for any other name. A device type is a short lowercase
/// label of 2 to 24 characters; it never holds a dot, so a section name stays one path.
pub(crate) fn device_type(section: &str) -> Option<&str> {
    section
        .strip_prefix(DEVICE_PREFIX)
        .filter(|t| is_device_type(t))
}

fn is_device_type(t: &str) -> bool {
    let mut chars = t.chars();
    (2..=24).contains(&t.len())
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether Conn knows a section of this name.
pub(crate) fn is_known(section: &str) -> bool {
    NAMED.contains(&section) || device_type(section).is_some()
}

/// What a null or empty `sidebarHiddenThreads` stores, whatever schema an empty list was sent with: one canonical empty
/// list, so a read confirms that the last hidden thread was shown.
fn empty_hidden_threads() -> Value {
    json!({"schema": 1, "threads": []})
}

/// Checks one section value of a patch at `path`. A null value removes the section and passes for every section but
/// `workspaces`, which always stays a list. Existence checks against the Gateway's tables go to the validator's lookups.
pub(crate) fn check(v: &mut Validator, section: &str, path: &str, value: &Value) {
    if value.is_null() && section != WORKSPACES {
        return;
    }
    let before = v.error_count();
    match section {
        WORKSPACES => workspaces(v, path, value),
        APPEARANCE => appearance(v, path, value),
        ATTACHED_THREADS | SIDEBAR_HIDDEN_THREADS => thread_set(v, path, value),
        PANELS => panels(v, path, value),
        _ => device(v, path, value),
    }
    if v.error_count() == before {
        let limit = match section {
            APPEARANCE => Some(MAX_APPEARANCE_BYTES),
            ATTACHED_THREADS | SIDEBAR_HIDDEN_THREADS => Some(MAX_THREADS_BYTES),
            PANELS => Some(MAX_PANELS_BYTES),
            _ if device_type(section).is_some() => Some(MAX_DEVICE_BYTES),
            _ => None,
        };
        if let Some(limit) = limit
            && encoded_size(value) > limit
        {
            v.fail(
                path,
                format!("The section is larger than {} KB.", limit / 1024),
            );
        }
    }
}

/// The value a section stores for the value a patch sent: the canonical empty list for an empty or null
/// `sidebarHiddenThreads`, and `panels` with its schema.
pub(crate) fn stored(section: &str, value: Value) -> Value {
    if section == SIDEBAR_HIDDEN_THREADS
        && (value.is_null() || value["threads"].as_array().is_some_and(Vec::is_empty))
    {
        return empty_hidden_threads();
    }
    if section == PANELS
        && let Value::Object(mut panels) = value
    {
        panels.insert("schema".into(), json!(PANELS_SCHEMA));
        return Value::Object(panels);
    }
    value
}

/// The document with one section replaced. A null value removes the section, and `devices` goes away with its last
/// device type.
pub(crate) fn with(settings: &mut Map<String, Value>, section: &str, value: Value) {
    let Some(kind) = device_type(section) else {
        if value.is_null() {
            settings.remove(section);
        } else {
            settings.insert(section.to_owned(), value);
        }
        return;
    };
    let mut devices = match settings.remove(DEVICES) {
        Some(Value::Object(devices)) => devices,
        _ => Map::new(),
    };
    if value.is_null() {
        devices.remove(kind);
    } else {
        devices.insert(kind.to_owned(), value);
    }
    if !devices.is_empty() {
        settings.insert(DEVICES.into(), Value::Object(devices));
    }
}

/// The size a value takes in the stored document.
pub(crate) fn encoded_size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len())
}

fn device_type_count(settings: &Map<String, Value>) -> usize {
    settings
        .get(DEVICES)
        .and_then(Value::as_object)
        .map_or(0, Map::len)
}

/// Refuses a document that grew past a limit only the whole document shows. A write that does not grow past what the
/// document held before passes, so a write that only shrinks a document already over a limit never fails.
pub(crate) fn check_limits(
    v: &mut Validator,
    settings: &Map<String, Value>,
    before: &Map<String, Value>,
) {
    let types = device_type_count(settings);
    if types > MAX_DEVICE_TYPES && types > device_type_count(before) {
        v.fail(
            "settings",
            format!("A profile holds at most {MAX_DEVICE_TYPES} device types."),
        );
    }
    let size = encoded_size(&Value::Object(settings.clone()));
    if size > MAX_DOCUMENT_BYTES && size > encoded_size(&Value::Object(before.clone())) {
        v.fail(
            "settings",
            format!(
                "The settings document is larger than {} MB.",
                MAX_DOCUMENT_BYTES / 1024 / 1024
            ),
        );
    }
}

// ---- workspaces ----

fn workspaces(v: &mut Validator, path: &str, value: &Value) {
    let Some(items) = v.list(path, value, 200) else {
        return;
    };
    let mut ids = BTreeSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("{path}.{i}");
        let Some(item) = v.object(
            &at,
            item,
            &[
                "id",
                "name",
                "color",
                "icon",
                "image",
                "projectRefs",
                "projectKeys",
            ],
        ) else {
            continue;
        };
        if let Some(id) = v.required_string(&at, item, "id", 100)
            && !ids.insert(id.to_owned())
        {
            v.fail(
                format!("{at}.id"),
                format!("The {at}.id field has a duplicate value."),
            );
        }
        v.required_string(&at, item, "name", 100);
        v.required_string(&at, item, "color", 32);
        match item.get("icon") {
            None => v.fail(
                format!("{at}.icon"),
                format!("The {at}.icon field must be present."),
            ),
            Some(Value::Null) => {}
            Some(icon) => {
                v.string(&format!("{at}.icon"), icon, 64);
            }
        }
        if let Some(image) = item.get("image").filter(|i| !i.is_null())
            && let Some(image) = v.string(&format!("{at}.image"), image, IMAGE_MAX_CHARS)
            && !is_image_data_url(image)
        {
            v.fail(
                format!("{at}.image"),
                format!("The {at}.image field must be a PNG, JPEG or WebP data URL."),
            );
        }
        if let Some(refs) = item.get("projectRefs")
            && let Some(refs) = v.list(&format!("{at}.projectRefs"), refs, 500)
        {
            for (j, r) in refs.iter().enumerate() {
                let rp = format!("{at}.projectRefs.{j}");
                if let Some(r) = v.string(&rp, r, 512)
                    && !is_project_ref(r)
                {
                    v.fail(
                        &rp,
                        format!("The {rp} field must be an environment id and a project, as <environment>:<project>."),
                    );
                }
            }
        }
        if let Some(keys) = item.get("projectKeys")
            && let Some(keys) = v.list(&format!("{at}.projectKeys"), keys, 500)
        {
            for (j, k) in keys.iter().enumerate() {
                v.string(&format!("{at}.projectKeys.{j}"), k, 512);
            }
        }
    }
}

fn is_image_data_url(image: &str) -> bool {
    let Some(data) = ["png", "jpeg", "webp"]
        .iter()
        .find_map(|t| image.strip_prefix(&format!("data:image/{t};base64,")))
    else {
        return false;
    };
    let body = data.trim_end_matches('=');
    !body.is_empty()
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/')
}

/// `<environment>:<project>`: no colon and no space before the colon, no space after it.
fn is_project_ref(r: &str) -> bool {
    r.split_once(':').is_some_and(|(env, project)| {
        !env.is_empty()
            && !project.is_empty()
            && !env.chars().any(char::is_whitespace)
            && !project.chars().any(char::is_whitespace)
    })
}

// ---- appearance ----

fn appearance(v: &mut Validator, path: &str, value: &Value) {
    let Some(a) = v.object(
        path,
        value,
        &["schema", "mode", "contrast", "themes", "customThemes"],
    ) else {
        return;
    };
    v.required_int(path, a, "schema", 1, 1000);
    v.required_in(path, a, "mode", &["light", "dark", "system"]);
    // The range of Conn's `appearanceContrast` setting.
    v.required_int(path, a, "contrast", 50, 200);
    if let Some(themes) = a.get("themes") {
        let tp = format!("{path}.themes");
        if let Some(themes) = v.object(&tp, themes, &["light", "dark"]) {
            if themes.is_empty() {
                v.fail(&tp, format!("The {tp} field must have at least 1 item."));
            }
            for slot in ["light", "dark"] {
                if let Some(s) = themes.get(slot) {
                    theme_slot(v, &format!("{tp}.{slot}"), s);
                }
            }
        }
    }
    if let Some(custom) = a.get("customThemes") {
        let cp = format!("{path}.customThemes");
        if let Some(custom) = v.list(&cp, custom, MAX_CUSTOM_THEMES) {
            let mut ids = BTreeSet::new();
            for (i, theme) in custom.iter().enumerate() {
                let at = format!("{cp}.{i}");
                let Some(t) = v.object(
                    &at,
                    theme,
                    &["id", "name", "appearance", "colors", "variants"],
                ) else {
                    continue;
                };
                if let Some(id) = v.required_string(&at, t, "id", 100)
                    && !ids.insert(id.to_owned())
                {
                    v.fail(
                        format!("{at}.id"),
                        format!("The {at}.id field has a duplicate value."),
                    );
                }
                v.required_string(&at, t, "name", 100);
                v.required_in(&at, t, "appearance", &["light", "dark"]);
                match t.get("colors") {
                    Some(colors) => color_map(v, &format!("{at}.colors"), colors),
                    None => v.fail(
                        format!("{at}.colors"),
                        format!("The {at}.colors field is required."),
                    ),
                }
                if let Some(variants) = t.get("variants") {
                    let vp = format!("{at}.variants");
                    if let Some(variants) = v.object(&vp, variants, &["light", "dark"]) {
                        if variants.is_empty() {
                            v.fail(&vp, format!("The {vp} field must have at least 1 item."));
                        }
                        for slot in ["light", "dark"] {
                            if let Some(c) = variants.get(slot) {
                                color_map(v, &format!("{vp}.{slot}"), c);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn theme_slot(v: &mut Validator, path: &str, value: &Value) {
    let Some(s) = v.object(
        path,
        value,
        &["id", "source", "name", "appearance", "colors"],
    ) else {
        return;
    };
    if s.is_empty() {
        v.fail(path, format!("The {path} field must have at least 1 item."));
        return;
    }
    v.required_string(path, s, "id", 100);
    v.required_in(
        path,
        s,
        "source",
        &["stock", "builtin", "custom", "published"],
    );
    if let Some(name) = s.get("name") {
        v.string(&format!("{path}.name"), name, 100);
    }
    if s.contains_key("appearance") {
        v.required_in(path, s, "appearance", &["light", "dark"]);
    }
    if let Some(colors) = s.get("colors") {
        color_map(v, &format!("{path}.colors"), colors);
    }
}

/// A map from color role to a CSS color. The charset keeps out anything that could carry markup or a url.
fn color_map(v: &mut Validator, path: &str, value: &Value) {
    let Some(colors) = value.as_object() else {
        v.fail(path, format!("The {path} field must be an object."));
        return;
    };
    if colors.is_empty() || colors.len() > MAX_THEME_COLORS {
        v.fail(
            path,
            format!("The {path} field must have between 1 and {MAX_THEME_COLORS} items."),
        );
        return;
    }
    if !colors.keys().all(|k| is_camel_key(k)) {
        v.fail(
            path,
            format!("The {path} keys must be color roles of at most 64 letters and digits."),
        );
        return;
    }
    for (role, color) in colors {
        let at = format!("{path}.{role}");
        if let Some(color) = v.string(&at, color, 64)
            && (color.is_empty()
                || !color
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "#(),.%/ -".contains(c)))
        {
            v.fail(&at, format!("The {at} field must be a CSS color."));
        }
    }
}

/// A camelCase name of at most 64 letters and digits that starts with a letter.
fn is_camel_key(key: &str) -> bool {
    let mut chars = key.chars();
    key.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric())
}

// ---- thread sets ----

/// A thread set: `{"schema": 1, "threads": [{"environmentId": "...", "threadId": "..."}]}`. The list sits in an object,
/// so an empty set keeps its shape. Each thread is named once.
fn thread_set(v: &mut Validator, path: &str, value: &Value) {
    let Some(set) = v.object(path, value, &["schema", "threads"]) else {
        return;
    };
    v.required_int(path, set, "schema", 1, 1000);
    let tp = format!("{path}.threads");
    let Some(threads) = set.get("threads") else {
        v.fail(&tp, format!("The {tp} field must be present."));
        return;
    };
    let Some(threads) = v.list(&tp, threads, MAX_THREADS) else {
        return;
    };
    let mut seen = BTreeSet::new();
    for (i, thread) in threads.iter().enumerate() {
        let at = format!("{tp}.{i}");
        let Some(t) = v.object(&at, thread, &["environmentId", "threadId"]) else {
            continue;
        };
        let environment = v.required_string(&at, t, "environmentId", usize::MAX);
        if let Some(e) = environment
            && !is_environment_id(e)
        {
            v.fail(
                format!("{at}.environmentId"),
                format!("The {at}.environmentId field must be 1 to 255 characters without spaces or colons."),
            );
        }
        let thread = v.required_string(&at, t, "threadId", usize::MAX);
        if let Some(t) = thread
            && !is_thread_id(t)
        {
            v.fail(
                format!("{at}.threadId"),
                format!("The {at}.threadId field must be 1 to 255 characters without spaces."),
            );
        }
        if let (Some(e), Some(t)) = (environment, thread)
            && !seen.insert(format!("{e}:{t}"))
        {
            v.fail(
                &tp,
                format!("The {tp} field names the thread {e}:{t} more than once."),
            );
        }
    }
}

/// An environment id has no colon, as in a workspace's `projectRefs`.
fn is_environment_id(id: &str) -> bool {
    (1..=255).contains(&id.chars().count()) && !id.chars().any(|c| c.is_whitespace() || c == ':')
}

fn is_thread_id(id: &str) -> bool {
    (1..=255).contains(&id.chars().count()) && !id.chars().any(char::is_whitespace)
}

// ---- panels ----

fn panels(v: &mut Validator, path: &str, value: &Value) {
    let Some(p) = v.object(path, value, &["schema", "items"]) else {
        return;
    };
    let sp = format!("{path}.schema");
    if p.get("schema").and_then(Value::as_i64) != Some(PANELS_SCHEMA)
        || !p.get("schema").is_some_and(Value::is_i64)
    {
        v.fail(&sp, format!("The {sp} field must be {PANELS_SCHEMA}."));
    }
    let ip = format!("{path}.items");
    let Some(items) = p.get("items") else {
        v.fail(&ip, format!("The {ip} field must be present."));
        return;
    };
    let Some(items) = v.list(&ip, items, MAX_PANELS) else {
        return;
    };
    let mut ids = BTreeSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("{ip}.{i}");
        if let Some(id) = item.get("id").and_then(Value::as_str)
            && !ids.insert(id.to_owned())
        {
            v.fail(
                format!("{at}.id"),
                format!("The {at}.id field has a duplicate value."),
            );
        }
        panel(v, &at, item);
    }
}

/// One panel. Fields Conn adds beyond these round-trip as they were sent.
fn panel(v: &mut Validator, path: &str, value: &Value) {
    let Some(item) = value.as_object() else {
        v.fail(path, "A panel must be an object.");
        return;
    };
    if let Some(id) = v.required_string(path, item, "id", usize::MAX)
        && !is_panel_id(id)
    {
        v.fail(
            format!("{path}.id"),
            format!("The {path}.id field must be 1 to 64 lowercase letters, digits and hyphens."),
        );
    }
    if item.get("driver").and_then(Value::as_str) == Some(LEGACY_DRIVER) {
        let dp = format!("{path}.driver");
        v.fail(
            &dp,
            format!(
                "The {dp} field must be orbit. Conn no longer ships built-in panels, so remove the builtin row."
            ),
        );
        return;
    }
    if v.required_in(path, item, "driver", &["orbit"]).is_none() {
        return;
    }
    v.required_string(path, item, "name", usize::MAX);
    if let Some(icon) = item.get("icon") {
        v.string(&format!("{path}.icon"), icon, usize::MAX);
    }
    for flag in ["enabled", "needsProject"] {
        if let Some(f) = item.get(flag)
            && !f.is_boolean()
        {
            v.fail(
                format!("{path}.{flag}"),
                format!("The {path}.{flag} field must be true or false."),
            );
        }
    }
    if let Some(order) = item.get("order")
        && !order.is_i64()
    {
        v.fail(
            format!("{path}.order"),
            format!("The {path}.order field must be an integer."),
        );
    }
    if let Some(settings) = item.get("settings")
        && !settings.is_object()
    {
        v.fail(
            format!("{path}.settings"),
            "Panel settings must be a JSON object.",
        );
    }
    orbit_panel(v, path, item);
}

/// An Orbit panel names its source Project by `orbitProject`, its API slug. A row may also carry `orbitProjectId`,
/// that Project's numeric ID, which must name the same Project. A slug-only row stays readable and desktop-only: the
/// phone shows a panel only when it opts in with `platforms` containing `mobile` and carries a valid `orbitProjectId`.
fn orbit_panel(v: &mut Validator, path: &str, item: &Map<String, Value>) {
    let project = v.required_string(path, item, "orbitProject", usize::MAX);
    let project_id = orbit_project_id(v, path, item);
    match (project, project_id) {
        (Some(slug), Some(id)) => v.lookup(Lookup {
            path: format!("{path}.orbitProjectId"),
            reference: Reference::ProjectId {
                slug: slug.to_owned(),
            },
            value: id.to_string(),
        }),
        (Some(slug), None) => v.lookup(Lookup {
            path: format!("{path}.orbitProject"),
            reference: Reference::Project,
            value: slug.to_owned(),
        }),
        (None, _) => {}
    }
    if panel_platforms(v, path, item) && project_id.is_none() {
        let field = format!("{path}.platforms");
        v.fail(
            &field,
            format!("A panel offered on {MOBILE} needs a numeric {path}.orbitProjectId."),
        );
    }
    if let Some(environment) = item.get("environmentId") {
        let field = format!("{path}.environmentId");
        if let Some(id) = v.string(&field, environment, 255) {
            if is_environment_id(id) {
                v.lookup(Lookup {
                    path: field,
                    reference: Reference::Environment,
                    value: id.to_owned(),
                });
            } else {
                v.fail(
                    &field,
                    format!("The {field} field must not contain spaces or colons."),
                );
            }
        }
    }
    let dev = item.get("dev");
    if !item.contains_key("url") && !item.contains_key("previewUrl") && dev.is_none() {
        v.fail(
            format!("{path}.url"),
            format!(
                "The {path}.url field is required when previewUrl and dev.url are not present."
            ),
        );
    }
    for field in ["url", "previewUrl"] {
        if let Some(url) = item.get(field) {
            let at = format!("{path}.{field}");
            if let Some(url) = v.string(&at, url, usize::MAX)
                && !is_web_url(url)
            {
                v.fail(
                    &at,
                    "Use an absolute HTTP or HTTPS URL without embedded credentials.",
                );
            }
        }
    }
    if let Some(tools) = item.get("tools") {
        let tp = format!("{path}.tools");
        match tools.as_array() {
            None => v.fail(&tp, "Panel tools must be a list."),
            Some(tools) if tools.len() > MAX_PANEL_TOOLS => v.fail(
                &tp,
                format!("The {tp} field must not have more than {MAX_PANEL_TOOLS} items."),
            ),
            Some(tools) => panel_tools(v, &tp, tools),
        }
    }
    if let Some(dev) = dev {
        let dp = format!("{path}.dev");
        let Some(dev) = dev.as_object() else {
            v.fail(&dp, "Panel dev must be a JSON object.");
            return;
        };
        if let Some(node) = v.required_string(&dp, dev, "node", usize::MAX) {
            v.lookup(Lookup {
                path: format!("{dp}.node"),
                reference: Reference::Node,
                value: node.to_owned(),
            });
        }
        if let Some(p) = v.required_string(&dp, dev, "path", usize::MAX)
            && (!p.starts_with('/') || p.contains('\0'))
        {
            v.fail(
                format!("{dp}.path"),
                format!("The {dp}.path field must be an absolute path."),
            );
        }
        if let Some(url) = v.required_string(&dp, dev, "url", usize::MAX)
            && !is_dev_url(url)
        {
            v.fail(
                format!("{dp}.url"),
                "Use an HTTP loopback URL with an explicit port or an HTTPS URL, with no credentials.",
            );
        }
    }
}

/// `orbitProjectId` when the row carries a valid one: a JSON integer of at least 1.
fn orbit_project_id(v: &mut Validator, path: &str, item: &Map<String, Value>) -> Option<i64> {
    let value = item.get("orbitProjectId")?;
    match value.as_i64() {
        Some(id) if value.is_i64() && id >= 1 => Some(id),
        _ => {
            let field = format!("{path}.orbitProjectId");
            v.fail(
                &field,
                format!("The {field} field must be an integer of at least 1."),
            );
            None
        }
    }
}

/// Checks `platforms`, a list of distinct names from [`PANEL_PLATFORMS`], and returns whether it opts in to mobile.
fn panel_platforms(v: &mut Validator, path: &str, item: &Map<String, Value>) -> bool {
    let Some(platforms) = item.get("platforms") else {
        return false;
    };
    let field = format!("{path}.platforms");
    let Some(platforms) = v.list(&field, platforms, PANEL_PLATFORMS.len()) else {
        return false;
    };
    let mut seen = BTreeSet::new();
    for (i, platform) in platforms.iter().enumerate() {
        let at = format!("{field}.{i}");
        match platform.as_str() {
            Some(name) if PANEL_PLATFORMS.contains(&name) => {
                if !seen.insert(name) {
                    v.fail(&at, format!("The {at} field has a duplicate value."));
                }
            }
            _ => v.fail(
                &at,
                format!(
                    "The {at} field must be one of {}.",
                    PANEL_PLATFORMS.join(", ")
                ),
            ),
        }
    }
    seen.contains(MOBILE)
}

/// Whether `found`, the Project an `orbitProjectId` names, is the one the panel's `orbitProject` slug names.
pub(crate) fn is_source_project(found: Option<&ProjectFacts>, slug: &str) -> bool {
    found.is_some_and(|project| project.slug == slug)
}

fn panel_tools(v: &mut Validator, path: &str, tools: &[Value]) {
    let mut names = BTreeSet::new();
    for (i, tool) in tools.iter().enumerate() {
        let at = format!("{path}.{i}");
        let Some(t) = v.object(&at, tool, &["name", "description", "inputSchema"]) else {
            continue;
        };
        if let Some(name) = v.required_string(&at, t, "name", usize::MAX) {
            if !is_tool_name(name) {
                v.fail(
                    format!("{at}.name"),
                    format!("The {at}.name field must be 1 to 100 letters, digits, dots, underscores and hyphens."),
                );
            } else if !names.insert(name.to_owned()) {
                v.fail(
                    format!("{at}.name"),
                    format!("The {at}.name field has a duplicate value."),
                );
            }
        }
        if let Some(description) = t.get("description") {
            v.string(&format!("{at}.description"), description, 500);
        }
        if let Some(schema) = t.get("inputSchema")
            && !(schema.is_null() || schema.is_object() || schema.is_array())
        {
            v.fail(
                format!("{at}.inputSchema"),
                "The input schema must be a JSON object, list or null.",
            );
        }
    }
}

fn is_panel_id(id: &str) -> bool {
    orbit_extension::is_panel_id(id)
}

/// Removes the panel rows whose `driver` is `builtin` from one stored profile, its `settings` document and its
/// `section_meta`. When it removes any, the `panels` section moves to its next version at `now`, so devices that hold
/// the old version refresh it, and the answer is `true`; its writer is null, since no node wrote the change. Every
/// other row, field and section stays as it was, and a document without such rows is left untouched, so running this
/// again changes nothing. A row is removed and never read as an Orbit row: it has no URL, Project or grant to keep.
pub(crate) fn drop_builtin_panels(
    settings: &mut Map<String, Value>,
    section_meta: &mut Map<String, Value>,
    now: &str,
) -> bool {
    let Some(items) = settings
        .get_mut(PANELS)
        .and_then(|p| p.get_mut("items"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let before = items.len();
    items.retain(|item| item.get("driver").and_then(Value::as_str) != Some(LEGACY_DRIVER));
    if items.len() == before {
        return false;
    }
    advance(section_meta, PANELS, now);
    true
}

/// Gives the `light` and `dark` theme slots of one stored profile that name Conn's stock theme `t3-code` its current ID,
/// `conn`. When it changes one, the `appearance` section moves to its next version as in [`drop_builtin_panels`]; every
/// other slot, field and section stays as it was.
pub(crate) fn rename_stock_theme(
    settings: &mut Map<String, Value>,
    section_meta: &mut Map<String, Value>,
    now: &str,
) -> bool {
    let Some(themes) = settings
        .get_mut(APPEARANCE)
        .and_then(|a| a.get_mut("themes"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut renamed = false;
    for slot in ["light", "dark"] {
        if let Some(id) = themes.get_mut(slot).and_then(|s| s.get_mut("id"))
            && id == "t3-code"
        {
            *id = json!("conn");
            renamed = true;
        }
    }
    if renamed {
        advance(section_meta, APPEARANCE, now);
    }
    renamed
}

/// Moves a section a migration changed to its next version at `now`. No node wrote it, so its writer is null.
fn advance(section_meta: &mut Map<String, Value>, section: &str, now: &str) {
    let read = section_meta
        .get(section)
        .and_then(|m| m["version"].as_i64())
        .unwrap_or(0);
    section_meta.insert(
        section.to_owned(),
        json!({"version": read + 1, "updated_at": now, "updated_by": null}),
    );
}

/// The enabled Orbit panel `panel_id` in a stored settings document, with the Project binding its row holds now. A
/// non-Orbit row, a disabled panel, a row without its `orbitProject` slug or with an invalid `orbitProjectId`, and an
/// unknown ID register nothing, so a removed or changed registration fails closed.
pub(crate) fn registered_orbit_panel(
    settings: &Map<String, Value>,
    panel_id: &str,
) -> Option<RegisteredPanel> {
    let item = settings
        .get(PANELS)?
        .get("items")?
        .as_array()?
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(panel_id))?;
    if item.get("driver").and_then(Value::as_str) != Some("orbit")
        || item.get("enabled") == Some(&Value::Bool(false))
    {
        return None;
    }
    let project_slug = item.get("orbitProject")?.as_str()?.to_owned();
    let project_id = match item.get("orbitProjectId") {
        None => None,
        Some(id) => Some(id.as_i64().filter(|id| *id >= 1)?),
    };
    Some(RegisteredPanel {
        project_slug,
        project_id,
    })
}

fn is_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 100
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// An absolute HTTP or HTTPS URL with a host, an optional port from 1 to 65535, and no credentials, spaces or control
/// characters.
fn is_web_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    else {
        return false;
    };
    if url
        .chars()
        .any(|c| c.is_ascii_control() || c == ' ' || c == '\\')
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        // A bracketed IPv6 host.
        let Some((host, after)) = v6.split_once(']') else {
            return false;
        };
        if !host
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return false;
        }
        if after.is_empty() {
            (host, None)
        } else if let Some(port) = after.strip_prefix(':') {
            (host, Some(port))
        } else {
            return false;
        }
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        if !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') || !c.is_ascii())
        {
            return false;
        }
        (host, port)
    };
    !host.is_empty()
        && port.is_none_or(|p| {
            !p.is_empty()
                && p.chars().all(|c| c.is_ascii_digit())
                && p.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p))
        })
}

/// A live-edit address: an HTTP loopback URL or an HTTPS URL, with no credentials.
fn is_dev_url(url: &str) -> bool {
    is_loopback_dev_url(url) || is_https_dev_url(url)
}

/// An HTTPS URL that passes [`is_web_url`] and whose host is a well-formed DNS name, IPv4 address or bracketed IPv6
/// address.
fn is_https_dev_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("https://") else {
        return false;
    };
    if !is_web_url(url) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some(v6) = authority.strip_prefix('[') {
        return v6
            .split_once(']')
            .is_some_and(|(host, _)| host.parse::<Ipv6Addr>().is_ok());
    }
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    is_dns_host(host)
}

/// A host name of dot-separated labels, each 1 to 63 bytes of letters, digits, `-` or `_` that neither starts nor
/// ends with `-`. A host of digits and dots only must be a valid IPv4 address.
fn is_dns_host(host: &str) -> bool {
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        })
}

/// An HTTP loopback URL (`localhost`, `127.0.0.1` or `[::1]`) with an explicit port from 1 to 65535 and no credentials.
fn is_loopback_dev_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    if url
        .chars()
        .any(|c| c.is_ascii_control() || c == ' ' || c == '\\')
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Some(port) = ["localhost:", "127.0.0.1:", "[::1]:"]
        .iter()
        .find_map(|host| authority.strip_prefix(host))
    else {
        return false;
    };
    !port.is_empty()
        && port.chars().all(|c| c.is_ascii_digit())
        && port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p))
}

// ---- devices ----

/// A device section: `{"schema": 1, "values": {...}}`, with up to 128 camelCase values. A value is a boolean, number,
/// string of at most 512 characters, null, or a list of up to 32 of those scalars.
fn device(v: &mut Validator, path: &str, value: &Value) {
    let Some(d) = v.object(path, value, &["schema", "values"]) else {
        return;
    };
    v.required_int(path, d, "schema", 1, 1000);
    let vp = format!("{path}.values");
    let Some(values) = d.get("values") else {
        v.fail(&vp, format!("The {vp} field is required."));
        return;
    };
    let Some(values) = values.as_object() else {
        v.fail(&vp, format!("The {vp} field must be an object."));
        return;
    };
    if values.is_empty() || values.len() > MAX_DEVICE_VALUES {
        v.fail(
            &vp,
            format!("The {vp} field must have between 1 and {MAX_DEVICE_VALUES} items."),
        );
        return;
    }
    if !values.keys().all(|k| is_camel_key(k)) {
        v.fail(
            &vp,
            format!("The {vp} keys must be camelCase names of at most 64 characters."),
        );
        return;
    }
    let scalar = |item: &Value| match item {
        Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => s.chars().count() <= MAX_DEVICE_STRING_CHARS,
        _ => false,
    };
    for (key, item) in values {
        let fine = item.is_null()
            || scalar(item)
            || item
                .as_array()
                .is_some_and(|l| l.len() <= MAX_DEVICE_LIST_ITEMS && l.iter().all(scalar));
        if !fine {
            v.fail(
                format!("{vp}.{key}"),
                format!(
                    "The {vp}.{key} value must be a boolean, number, string of at most {MAX_DEVICE_STRING_CHARS} characters, null, or a list of up to {MAX_DEVICE_LIST_ITEMS} of those scalars."
                ),
            );
        }
    }
}

#[cfg(test)]
#[path = "sections_tests.rs"]
mod tests;
