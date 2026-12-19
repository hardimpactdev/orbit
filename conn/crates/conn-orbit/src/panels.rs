//! Orbit-hosted web panel descriptors synced through a Conn profile's `panels` section.
//!
//! Lets Conn clients load Orbit-hosted chromeless web panels without hardcoding URLs or tool
//! schemas in `ConnApp`. A panel is desktop-only unless its row opts in to `mobile` and names the
//! numeric `orbitProjectId` of its source Orbit Project.

pub mod bridge_guard;

use std::net::{Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Host;

fn is_loopback_host(host: Option<Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    }
}

/// True when `raw` is a loopback `http://` or `https://` URL (`127.0.0.1`, `localhost`, or
/// `[::1]`) with no embedded credentials.
#[must_use]
pub fn is_loopback_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    is_loopback_host(parsed.host())
}

/// Validates a profile panel route.
#[must_use]
pub fn is_valid_panel_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => parsed.host().is_some(),
        "http" => is_loopback_host(parsed.host()),
        _ => false,
    }
}

/// The serialized origin (`scheme://host[:port]`) of a valid panel URL, or `None`.
#[must_use]
pub fn panel_url_origin(raw: &str) -> Option<String> {
    if !is_valid_panel_url(raw) {
        return None;
    }
    let origin = url::Url::parse(raw.trim()).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Target client platform for an Orbit-synced web panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrbitPanelPlatform {
    Desktop,
    Mobile,
}

/// Tool schema exposed by an Orbit-advertised web panel (`handleToolCall`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitPanelTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, alias = "input_schema")]
    pub input_schema: Value,
}

/// Descriptor for one dynamic web panel synced via a Conn profile (`panels` section).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrbitPanelDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    /// Canonical default route URL for this panel (typically the `default` Orbit Instance).
    pub url: String,
    /// Optional active route override (e.g. an Orbit feature Instance route) without losing `url`.
    #[serde(
        default,
        alias = "preview_url",
        skip_serializing_if = "Option::is_none"
    )]
    pub preview_url: Option<String>,
    /// Optional Orbit Project slug backing this panel (e.g. `"orbit-panel"`).
    #[serde(
        default,
        alias = "orbit_project",
        skip_serializing_if = "Option::is_none"
    )]
    pub orbit_project: Option<String>,
    /// Numeric ID of the source Orbit Project. The Gateway checks it names the same Project as
    /// `orbit_project`; a panel needs it before it can be offered on mobile.
    #[serde(
        default,
        alias = "orbit_project_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub orbit_project_id: Option<i64>,
    /// Numeric ID of the Orbit Instance whose route this registration mounts. With
    /// `orbit_project_id` it names the only Project and Instance a desktop Nodes relay offered
    /// through this panel may target.
    #[serde(
        default,
        alias = "orbit_instance_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub orbit_instance_id: Option<i64>,
    #[serde(default, alias = "needs_project")]
    pub needs_project: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<OrbitPanelPlatform>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// The page registers its tools at run time through WebMCP (`navigator.modelContext`), so
    /// Conn may start it hidden to list them and may call a tool the row does not declare.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub webmcp: bool,
    #[serde(default)]
    pub tools: Vec<OrbitPanelTool>,
}

impl OrbitPanelDescriptor {
    /// Returns `true` when this panel should be offered on `platform`.
    ///
    /// Mobile is an opt-in: a missing, empty or unrecognized `platforms` list means desktop-only.
    /// A panel is offered on mobile only when it lists `mobile` and carries a numeric
    /// `orbit_project_id`, so legacy slug-only rows never reach the phone.
    #[must_use]
    pub fn supports_platform(&self, platform: OrbitPanelPlatform) -> bool {
        match platform {
            OrbitPanelPlatform::Desktop => {
                self.platforms.is_empty() || self.platforms.contains(&platform)
            }
            OrbitPanelPlatform::Mobile => {
                self.platforms.contains(&platform) && self.orbit_project_id.is_some()
            }
        }
    }

    /// Returns the active URL to load for this panel (`preview_url` when set and non-empty, else
    /// canonical `url`).
    #[must_use]
    pub fn effective_url(&self) -> &str {
        self.preview_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.url.trim())
    }

    /// True when `preview_url` points to a different route than the canonical default `url`.
    #[must_use]
    pub fn is_preview_active(&self) -> bool {
        self.preview_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|preview| preview != self.url.trim())
    }
}

/// Leniently decodes a list of panel rows.
///
/// Accepts:
/// - `{ "panels": [ ... ] }`
/// - `{ "data": { "panels": [ ... ] } }`
/// - `{ "data": [ ... ] }`
/// - `[ ... ]`
///
/// Individual malformed panel rows are skipped rather than failing the whole list.
#[must_use]
pub fn decode_panels(json: &Value) -> Option<Vec<OrbitPanelDescriptor>> {
    let rows = json
        .get("panels")
        .and_then(Value::as_array)
        .or_else(|| {
            json.get("data").and_then(|data| {
                data.get("panels")
                    .and_then(Value::as_array)
                    .or_else(|| data.as_array())
            })
        })
        .or_else(|| json.as_array())?;

    Some(rows.iter().filter_map(decode_panel).collect())
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// A valid `orbitProjectId` or `orbitInstanceId`: a JSON integer of at least 1.
fn decode_project_id(value: Option<&Value>) -> Option<i64> {
    value?.as_i64().filter(|id| *id >= 1)
}

fn decode_platforms(value: Option<&Value>) -> Vec<OrbitPanelPlatform> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let platform = match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" => OrbitPanelPlatform::Desktop,
            "mobile" => OrbitPanelPlatform::Mobile,
            _ => continue,
        };
        if !out.contains(&platform) {
            out.push(platform);
        }
    }
    out
}

fn decode_capabilities(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let cap = raw.trim();
        if !cap.is_empty() && !out.iter().any(|existing| existing == cap) {
            out.push(cap.to_owned());
        }
    }
    out
}

pub(crate) fn decode_panel(value: &Value) -> Option<OrbitPanelDescriptor> {
    let obj = value.as_object()?;
    let id = optional_text(obj.get("id"))?;
    let name = optional_text(obj.get("name"))?;
    let url = optional_text(obj.get("url"))?;
    let preview_url = optional_text(obj.get("previewUrl").or_else(|| obj.get("preview_url")));
    let orbit_project = optional_text(obj.get("orbitProject").or_else(|| obj.get("orbit_project")));
    let orbit_project_id = decode_project_id(
        obj.get("orbitProjectId")
            .or_else(|| obj.get("orbit_project_id")),
    );
    let orbit_instance_id = decode_project_id(
        obj.get("orbitInstanceId")
            .or_else(|| obj.get("orbit_instance_id")),
    );
    let icon = optional_text(obj.get("icon"));
    let needs_project = obj
        .get("needsProject")
        .or_else(|| obj.get("needs_project"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let platforms = decode_platforms(obj.get("platforms"));
    let capabilities = decode_capabilities(obj.get("capabilities"));
    let webmcp = obj.get("webmcp").and_then(Value::as_bool).unwrap_or(false);
    let tools = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(decode_tool).collect())
        .unwrap_or_default();

    Some(OrbitPanelDescriptor {
        id,
        name,
        icon,
        url,
        preview_url,
        orbit_project,
        orbit_project_id,
        orbit_instance_id,
        needs_project,
        platforms,
        capabilities,
        webmcp,
        tools,
    })
}

/// Serializes one [`OrbitPanelDescriptor`] into the canonical camelCase Gateway wire shape
/// expected by `PATCH /api/v1/conn/profiles/{id}/settings` (`sections.panels.value.items[*]`).
#[must_use]
pub fn panel_to_wire(panel: &OrbitPanelDescriptor) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".to_owned(), Value::String(panel.id.trim().to_owned()));
    obj.insert(
        "name".to_owned(),
        Value::String(panel.name.trim().to_owned()),
    );
    obj.insert("url".to_owned(), Value::String(panel.url.trim().to_owned()));
    if let Some(preview_url) = panel
        .preview_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert(
            "previewUrl".to_owned(),
            Value::String(preview_url.to_owned()),
        );
    }
    if let Some(orbit_project) = panel
        .orbit_project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert(
            "orbitProject".to_owned(),
            Value::String(orbit_project.to_owned()),
        );
    }
    if let Some(id) = panel.orbit_project_id.filter(|id| *id >= 1) {
        obj.insert("orbitProjectId".to_owned(), Value::from(id));
    }
    if let Some(id) = panel.orbit_instance_id.filter(|id| *id >= 1) {
        obj.insert("orbitInstanceId".to_owned(), Value::from(id));
    }
    if let Some(icon) = panel
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        obj.insert("icon".to_owned(), Value::String(icon.to_owned()));
    }
    obj.insert("needsProject".to_owned(), Value::Bool(panel.needs_project));
    if !panel.platforms.is_empty() {
        let mut deduped = Vec::new();
        for p in &panel.platforms {
            if !deduped.contains(p) {
                deduped.push(*p);
            }
        }
        obj.insert(
            "platforms".to_owned(),
            Value::Array(
                deduped
                    .into_iter()
                    .map(|p| {
                        Value::String(match p {
                            OrbitPanelPlatform::Desktop => "desktop".to_owned(),
                            OrbitPanelPlatform::Mobile => "mobile".to_owned(),
                        })
                    })
                    .collect(),
            ),
        );
    }
    if !panel.capabilities.is_empty() {
        let mut deduped = Vec::new();
        for cap in &panel.capabilities {
            let trimmed = cap.trim();
            if !trimmed.is_empty() && !deduped.iter().any(|existing| existing == trimmed) {
                deduped.push(trimmed.to_owned());
            }
        }
        if !deduped.is_empty() {
            obj.insert(
                "capabilities".to_owned(),
                Value::Array(deduped.into_iter().map(Value::String).collect()),
            );
        }
    }
    if panel.webmcp {
        obj.insert("webmcp".to_owned(), Value::Bool(true));
    }
    if !panel.tools.is_empty() {
        let tools: Vec<Value> = panel
            .tools
            .iter()
            .filter_map(|tool| {
                let name = tool.name.trim();
                if name.is_empty() {
                    return None;
                }
                let mut t = serde_json::Map::new();
                t.insert("name".to_owned(), Value::String(name.to_owned()));
                let desc = tool.description.trim();
                if !desc.is_empty() {
                    t.insert("description".to_owned(), Value::String(desc.to_owned()));
                }
                if tool.input_schema.is_object() || tool.input_schema.is_array() {
                    t.insert("inputSchema".to_owned(), tool.input_schema.clone());
                }
                Some(Value::Object(t))
            })
            .collect();
        if !tools.is_empty() {
            obj.insert("tools".to_owned(), Value::Array(tools));
        }
    }
    Value::Object(obj)
}

fn decode_tool(value: &Value) -> Option<OrbitPanelTool> {
    let obj = value.as_object()?;
    let name = optional_text(obj.get("name"))?;
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let input_schema = obj
        .get("inputSchema")
        .or_else(|| obj.get("input_schema"))
        .cloned()
        .unwrap_or(Value::Null);

    Some(OrbitPanelTool {
        name,
        description,
        input_schema,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn panel(extra: &Value) -> OrbitPanelDescriptor {
        let mut row = json!({ "id": "tasks", "name": "Tasks", "url": "https://tasks.orbit" });
        for (key, value) in extra.as_object().expect("object") {
            row[key] = value.clone();
        }
        decode_panel(&row).expect("decoded panel")
    }

    fn platforms(panel: &OrbitPanelDescriptor) -> (bool, bool) {
        (
            panel.supports_platform(OrbitPanelPlatform::Desktop),
            panel.supports_platform(OrbitPanelPlatform::Mobile),
        )
    }

    #[test]
    fn orbit_instance_id_decodes_only_positive_integers_and_round_trips() {
        let row = panel(&json!({ "orbitProjectId": 31, "orbitInstanceId": 502 }));
        assert_eq!(
            (row.orbit_project_id, row.orbit_instance_id),
            (Some(31), Some(502))
        );
        let wire = panel_to_wire(&row);
        assert_eq!(wire["orbitInstanceId"], 502);
        assert_eq!(decode_panel(&wire).as_ref(), Some(&row));
        assert_eq!(
            panel(&json!({ "orbit_instance_id": 9 })).orbit_instance_id,
            Some(9)
        );
        for id in [json!("502"), json!(0), json!(-1), json!(5.5), json!(null)] {
            let row = panel(&json!({ "orbitInstanceId": id }));
            assert_eq!(row.orbit_instance_id, None, "{id}");
            assert!(panel_to_wire(&row).get("orbitInstanceId").is_none(), "{id}");
        }
    }

    #[test]
    fn empty_platforms_stay_desktop_only_and_require_mobile_opt_in() {
        // Missing, empty and unknown platform lists are desktop-only, even with a project ID.
        for extra in [
            json!({}),
            json!({ "platforms": [] }),
            json!({ "platforms": ["tablet", 3] }),
            json!({ "orbitProjectId": 7 }),
            json!({ "orbitProjectId": 7, "platforms": [] }),
            json!({ "orbitProjectId": 7, "platforms": ["watch"] }),
        ] {
            assert_eq!(platforms(&panel(&extra)), (true, false), "{extra}");
        }

        // A legacy slug-only row never reaches the phone, even when it lists `mobile`.
        let legacy = panel(&json!({ "orbitProject": "orbit", "platforms": ["desktop", "mobile"] }));
        assert_eq!(legacy.orbit_project_id, None);
        assert_eq!(platforms(&legacy), (true, false));

        // Non-numeric or non-positive IDs do not count.
        for id in [json!("7"), json!(0), json!(-3), json!(7.5)] {
            let row = panel(&json!({ "orbitProjectId": id, "platforms": ["mobile"] }));
            assert_eq!(row.orbit_project_id, None, "{id}");
            assert_eq!(platforms(&row), (false, false), "{id}");
        }

        // Explicit opt-in plus a numeric source Project ID.
        let both = panel(&json!({
            "orbitProject": "orbit", "orbitProjectId": 7, "platforms": ["desktop", "mobile"]
        }));
        assert_eq!(both.orbit_project_id, Some(7));
        assert_eq!(platforms(&both), (true, true));
        let phone = panel(&json!({ "orbit_project_id": 7, "platforms": ["Mobile"] }));
        assert_eq!(platforms(&phone), (false, true));

        // The ID survives the wire and serde round trips.
        let wire = panel_to_wire(&both);
        assert_eq!(wire["orbitProjectId"], 7);
        assert_eq!(wire["platforms"], json!(["desktop", "mobile"]));
        assert_eq!(decode_panel(&wire).as_ref(), Some(&both));
        let serde: OrbitPanelDescriptor =
            serde_json::from_value(serde_json::to_value(&both).unwrap()).unwrap();
        assert_eq!(serde, both);
        assert!(panel_to_wire(&legacy).get("orbitProjectId").is_none());
    }

    #[test]
    fn decode_panels_skips_malformed_rows_and_accepts_envelopes() {
        let rows = json!([
            { "id": "valid", "name": "Valid", "url": "https://valid.orbit" },
            { "id": "", "name": "Blank ID", "url": "https://a.orbit" },
            { "id": "missing-url", "name": "No URL" },
            { "id": "missing-name", "url": "https://b.orbit" }
        ]);
        for envelope in [
            json!({ "panels": rows }),
            json!({ "data": { "panels": rows } }),
            json!({ "data": rows }),
            rows,
        ] {
            let panels = decode_panels(&envelope).expect("panels");
            assert_eq!(panels.len(), 1);
            assert_eq!(panels[0].id, "valid");
        }
        assert!(decode_panels(&json!({ "unexpected": true })).is_none());
    }
}
