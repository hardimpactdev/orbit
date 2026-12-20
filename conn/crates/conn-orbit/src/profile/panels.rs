//! The profile's schema-2 panel list. Writes start from the original JSON so extensions
//! and unsupported rows survive edits by clients that cannot decode them.

use super::{
    MAX_CONFLICT_ATTEMPTS, MAX_PROFILE_PANELS, OrbitProfileClient, OrbitProfileSettings,
    PANELS_SECTION, ProfileError, ProfileResult, SectionPatch, gateway_value, invalid,
};
use crate::panels::{
    OrbitPanelDescriptor, decode_panel, is_valid_panel_url, panel_to_wire, panel_url_origin,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const SCHEMA: i64 = 2;

type RawObject = IndexMap<String, Box<RawValue>>;

enum PanelUpdate {
    Patch,
    Unchanged,
    MissingItem,
}

#[derive(Clone, Debug)]
pub struct ProfilePanelsSection {
    fields: RawObject,
    rows: Vec<Box<RawValue>>,
}

/// The row's `driver`. A row whose driver is not listed here, including a legacy `builtin`
/// row, decodes as [`ProfilePanelRow::Unknown`] and is carried through edits unchanged.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(
    tag = "driver",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum PanelDriver {
    Orbit {
        url: Option<String>,
        #[serde(alias = "preview_url")]
        preview_url: Option<String>,
        dev: Option<Value>,
        #[serde(alias = "orbit_project")]
        orbit_project: Option<String>,
        /// Tool descriptors can contain arbitrary schemas and extension properties.
        #[serde(default)]
        tools: Vec<Value>,
    },
}

impl PanelDriver {
    /// The row's own valid `url` and `dev.url`, in that order. A `previewUrl` is never one.
    fn registered_urls(&self) -> impl Iterator<Item = &str> {
        let Self::Orbit { url, dev, .. } = self;
        let dev_url = dev
            .as_ref()
            .and_then(|dev| dev.get("url"))
            .and_then(Value::as_str);
        [url.as_deref(), dev_url]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|url| is_valid_panel_url(url))
    }

    /// The route to load after clearing a preview override.
    fn default_url(&self) -> Option<&str> {
        self.registered_urls().next()
    }

    /// The origins this registration names: those of its own `url` and `dev.url`. A `previewUrl`
    /// is a route an agent can set, so it never registers an origin; it is at a registered origin
    /// only when its origin equals one of these. A row with only a `previewUrl` has none.
    #[must_use]
    pub fn registered_origins(&self) -> BTreeSet<String> {
        self.registered_urls()
            .filter_map(panel_url_origin)
            .collect()
    }

    fn preview_url(&self) -> Option<&str> {
        let Self::Orbit { preview_url, .. } = self;
        preview_url
            .as_deref()
            .map(str::trim)
            .filter(|url| is_valid_panel_url(url))
    }

    fn is_known(&self) -> bool {
        let Self::Orbit { url, .. } = self;
        // A declared URL still identifies an editable profile row even if Conn cannot load it.
        url.as_deref().is_some_and(|url| !url.trim().is_empty())
            || self.default_url().is_some()
            || self.preview_url().is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelItem {
    pub id: String,
    #[serde(flatten)]
    pub driver: PanelDriver,
    pub name: Option<String>,
    pub icon: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    pub order: Option<i64>,
    #[serde(default, alias = "needs_project")]
    pub needs_project: bool,
    pub settings: Option<Map<String, Value>>,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug)]
pub enum ProfilePanelRow<'a> {
    Known(PanelItem),
    /// Unsupported driver, invalid id or a shape this client cannot use.
    Unknown(&'a RawValue),
}

fn decode_item(raw: &RawValue) -> ProfilePanelRow<'_> {
    if let Ok(item) = serde_json::from_str::<PanelItem>(raw.get())
        && item.driver.is_known()
        && (1..=64).contains(&item.id.len())
        && item
            .id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        ProfilePanelRow::Known(item)
    } else {
        ProfilePanelRow::Unknown(raw)
    }
}

/// A change to one property. Clearing an optional property removes its key.
#[derive(Debug, Clone)]
pub enum ProfilePanelEdit {
    Name(Option<String>),
    Icon(Option<String>),
    Enabled(bool),
    Order(Option<i64>),
    NeedsProject(bool),
    Settings(Option<Map<String, Value>>),
    Url(String),
    PreviewUrl(Option<String>),
    OrbitProject(Option<String>),
    Tools(Vec<Value>),
}

impl ProfilePanelEdit {
    fn field(&self) -> Result<(&'static str, Option<Value>), ProfileError> {
        let field = match self {
            Self::Name(s) => ("name", s.clone().map(Value::String)),
            Self::Icon(s) => ("icon", s.clone().map(Value::String)),
            Self::Enabled(b) => ("enabled", Some(Value::Bool(*b))),
            Self::Order(n) => ("order", n.map(Value::from)),
            Self::NeedsProject(b) => ("needsProject", Some(Value::Bool(*b))),
            // Settings keys and tool schemas are opaque to the sync library.
            Self::Settings(map) => {
                return Ok((
                    "settings",
                    map.clone().filter(|m| !m.is_empty()).map(Value::Object),
                ));
            }
            Self::Tools(tools) => {
                return Ok(("tools", Some(Value::Array(tools.clone()))));
            }
            Self::Url(s) if !s.trim().is_empty() => ("url", Some(Value::String(s.clone()))),
            Self::Url(_) => return Err(invalid("panels item url")),
            Self::PreviewUrl(s) => ("previewUrl", s.clone().map(Value::String)),
            Self::OrbitProject(s) => ("orbitProject", s.clone().map(Value::String)),
        };
        let (key, value) = field;
        let normalized = value.map(|v| gateway_value(&v));
        Ok((key, normalized))
    }
}

/// Parse an in-memory settings document. Gateway reads retain the raw tokens via
/// [`OrbitProfileSettings::profile_panels`].
pub fn parse_profile_panels(value: &Value) -> Option<ProfilePanelsSection> {
    ProfilePanelsSection::from_json(&value.to_string())
}

impl OrbitProfileSettings {
    pub fn profile_panels(&self) -> ProfileResult<Option<ProfilePanelsSection>> {
        let parsed = match self.panels_json.as_deref() {
            Some(raw) => ProfilePanelsSection::from_json(raw),
            None => match self.document.get(PANELS_SECTION) {
                Some(raw) => parse_profile_panels(raw),
                None => return Ok(None),
            },
        };
        parsed.map(Some).ok_or_else(|| invalid("panels"))
    }
}

/// Encode the schema-2 section, carrying unknown values through as their original JSON.
pub fn profile_panels_to_wire(section: &ProfilePanelsSection) -> ProfileResult<Box<RawValue>> {
    let mut fields = section.fields.clone();
    fields.insert("items".into(), raw_value(&section.rows)?);
    raw_value(&fields)
}

fn raw_value(value: &impl Serialize) -> ProfileResult<Box<RawValue>> {
    to_raw_value(value).map_err(|_| invalid("panels"))
}

impl ProfilePanelsSection {
    pub fn from_json(json: &str) -> Option<Self> {
        let mut fields: RawObject = serde_json::from_str(json).ok()?;
        let schema: i64 = serde_json::from_str(fields.get("schema")?.get()).ok()?;
        if !matches!(schema, 1 | SCHEMA) {
            return None;
        }
        let items = fields.get_mut("items")?;
        let mut rows: Vec<Box<RawValue>> = serde_json::from_str(items.get()).ok()?;
        if rows.len() > MAX_PROFILE_PANELS {
            return None;
        }
        // Keep the slot in place for encoding, without retaining a second copy of the list.
        *items = RawValue::NULL.to_owned();
        fields.insert("schema".into(), to_raw_value(&SCHEMA).ok()?);
        for row in &mut rows {
            let Ok(mut object) = serde_json::from_str::<RawObject>(row.get()) else {
                continue;
            };
            if !object.contains_key("driver") {
                object.insert("driver".into(), to_raw_value("orbit").ok()?);
                let migrated = to_raw_value(&object).ok()?;
                if matches!(decode_item(&migrated), ProfilePanelRow::Known(_)) {
                    *row = migrated;
                }
            }
        }
        Some(Self { fields, rows })
    }

    pub fn items(&self) -> impl Iterator<Item = ProfilePanelRow<'_>> {
        self.rows.iter().map(|row| decode_item(row))
    }

    /// Each row with the JSON it was read from, for properties [`PanelItem`] does not decode
    /// (such as `platforms`).
    pub fn items_with_raw(&self) -> impl Iterator<Item = (&RawValue, ProfilePanelRow<'_>)> {
        self.rows.iter().map(|row| (&**row, decode_item(row)))
    }

    /// Disabled profile rows suppress discovery entries with the same id.
    pub fn disabled_ids(&self) -> HashSet<String> {
        self.items()
            .filter_map(|row| match row {
                ProfilePanelRow::Known(item) if !item.enabled => Some(item.id),
                _ => None,
            })
            .collect()
    }

    /// The existing web-panel UI consumes only usable Orbit descriptors.
    pub fn orbit_descriptors(&self) -> Vec<OrbitPanelDescriptor> {
        let mut seen = HashSet::new();
        self.rows
            .iter()
            .filter_map(|raw| {
                let ProfilePanelRow::Known(item) = decode_item(raw) else {
                    return None;
                };
                if !item.enabled || !seen.insert(item.id.clone()) {
                    return None;
                }
                orbit_descriptor(raw, &item).filter(|panel| is_valid_panel_url(&panel.url))
            })
            .collect()
    }

    /// An id must identify a single row before we modify it.
    fn index(&self, id: &str) -> ProfileResult<Option<usize>> {
        let mut indices = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                serde_json::from_str::<RawObject>(row.get()).is_ok_and(|item| {
                    item.get("id").is_some_and(|raw| {
                        serde_json::from_str::<String>(raw.get()).is_ok_and(|value| value == id)
                    })
                })
            })
            .map(|(index, _)| index);
        let first = indices.next();
        if indices.next().is_some() {
            return Err(invalid("duplicate panels item id"));
        }
        Ok(first)
    }

    fn edit(&mut self, id: &str, edit: &ProfilePanelEdit) -> ProfileResult<PanelUpdate> {
        let Some(index) = self.index(id)? else {
            return Ok(PanelUpdate::MissingItem);
        };
        let row = &mut self.rows[index];
        let ProfilePanelRow::Known(item) = decode_item(row) else {
            return Err(invalid("panels item driver"));
        };
        let (key, value) = edit.field()?;
        if key == "previewUrl" {
            return edit_preview_url(row, &item.driver, value);
        }
        replace_field(row, key, value)?;
        Ok(PanelUpdate::Patch)
    }
}

fn edit_preview_url(
    row: &mut Box<RawValue>,
    driver: &PanelDriver,
    value: Option<Value>,
) -> ProfileResult<PanelUpdate> {
    let requested = value.as_ref().and_then(Value::as_str);
    let default = driver.default_url();
    if default.is_none()
        && let Some(preview) = driver.preview_url()
    {
        if let Some(next) = requested {
            if !is_valid_panel_url(next) {
                return Err(invalid("panels item previewUrl"));
            }
            if next != preview {
                return Err(ProfileError::PreviewOnlyRoute);
            }
        }
        return Ok(PanelUpdate::Unchanged);
    }
    let next = requested.filter(|url| Some(*url) != default);
    replace_field(row, "previewUrl", next.map(Value::from))?;
    supersede_route(row)?;
    Ok(PanelUpdate::Patch)
}

/// A manual route edit always wins over a task that claimed the route: clear `routeOwner` and
/// move `routeGeneration` on, so the task's conditional restore no longer matches.
fn supersede_route(row: &mut Box<RawValue>) -> ProfileResult<()> {
    let next = route_generation(row).saturating_add(1);
    replace_field(row, "routeOwner", None)?;
    replace_field(row, "routeGeneration", Some(Value::from(next)))
}

fn orbit_descriptor(raw: &RawValue, item: &PanelItem) -> Option<OrbitPanelDescriptor> {
    let mut row: Map<String, Value> = serde_json::from_str(raw.get()).ok()?;
    let preview = item.driver.preview_url();
    // With no loadable route, retain the raw URL so an upsert can still repair the row. A
    // preview-only row loads its preview through `url`, but `url` then names a route, not a
    // registration: bridge access follows `PanelDriver::registered_origins` only.
    if let Some(default) = item.driver.default_url().or(preview) {
        row.insert("url".into(), default.into());
    }
    if row
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(|name| name.trim().is_empty())
    {
        row.insert("name".into(), item.id.clone().into());
    }
    let mut descriptor = decode_panel(&Value::Object(row))?;
    descriptor.preview_url = preview.map(str::to_owned);
    Some(descriptor)
}

fn replace_field(row: &mut Box<RawValue>, key: &str, value: Option<Value>) -> ProfileResult<()> {
    let mut object: RawObject =
        serde_json::from_str(row.get()).map_err(|_| invalid("panels item"))?;
    if let Some(alias) = match key {
        "previewUrl" => Some("preview_url"),
        "orbitProject" => Some("orbit_project"),
        "orbitProjectId" => Some("orbit_project_id"),
        "needsProject" => Some("needs_project"),
        _ => None,
    } {
        object.shift_remove(alias);
    }
    if let Some(value) = value {
        object.insert(key.into(), raw_value(&value)?);
    } else {
        object.shift_remove(key);
    }
    *row = raw_value(&object)?;
    Ok(())
}

/// `routeOwner` of a panel row: the task that switched the row's `previewUrl` to its preview, and
/// what a conditional restore must find before it puts `previousRoute` back. The row's `id` is
/// the panel, so the owner does not repeat it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelRouteOwner {
    pub task_id: i64,
    /// The row's `routeGeneration` the claim wrote.
    pub route_generation: u64,
    /// The row's `previewUrl` before the claim; `None` when the row showed its default route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_route: Option<String>,
    /// The `previewUrl` the claim wrote.
    pub expected_route: String,
    /// The origin of `expectedRoute`.
    pub expected_origin: String,
}

impl PanelRouteOwner {
    /// A well-formed owner: a task id, valid routes and the origin of `expectedRoute`.
    fn checked(self) -> Option<Self> {
        let previous = self
            .previous_route
            .as_deref()
            .is_none_or(is_valid_panel_url);
        let origin = panel_url_origin(&self.expected_route)
            .is_some_and(|origin| origin == self.expected_origin);
        (self.task_id >= 1 && previous && origin).then_some(self)
    }
}

/// The row's `routeGeneration`: `0` when absent or not an unsigned integer.
fn route_generation(row: &RawValue) -> u64 {
    serde_json::from_str::<RawObject>(row.get())
        .ok()
        .and_then(|object| serde_json::from_str::<u64>(object.get("routeGeneration")?.get()).ok())
        .unwrap_or(0)
}

/// The row's `routeOwner`. A missing, partial, wrong-type or inconsistent owner is no owner.
fn route_owner(row: &RawValue) -> Option<PanelRouteOwner> {
    let object = serde_json::from_str::<RawObject>(row.get()).ok()?;
    serde_json::from_str::<PanelRouteOwner>(object.get("routeOwner")?.get())
        .ok()?
        .checked()
}

/// The row's numeric `orbitProjectId` (or legacy `orbit_project_id`), when it is at least 1.
fn row_project_id(row: &RawValue) -> Option<i64> {
    let object = serde_json::from_str::<Map<String, Value>>(row.get()).ok()?;
    object
        .get("orbitProjectId")
        .or_else(|| object.get("orbit_project_id"))?
        .as_i64()
        .filter(|id| *id >= 1)
}

/// An enabled hosted (`PanelDriver::Orbit`) panel of one Orbit Project whose route a task may
/// switch to its preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedPanelRoute {
    pub panel_id: String,
    /// The row's `name`, or its id when it has none.
    pub title: String,
    pub project_id: i64,
    /// The route shown after clearing a preview override.
    pub default_url: String,
    /// The row's current `previewUrl`, if any.
    pub preview_url: Option<String>,
    pub route_generation: u64,
    pub route_owner: Option<PanelRouteOwner>,
}

impl HostedPanelRoute {
    /// The route the panel shows now.
    #[must_use]
    pub fn current_url(&self) -> &str {
        self.preview_url.as_deref().unwrap_or(&self.default_url)
    }
}

/// A task's request to show its preview in a hosted panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelRouteClaimRequest {
    /// The exact canonical row id.
    pub panel_id: String,
    /// `TaskSummary.project.id`; it must equal the row's numeric `orbitProjectId`.
    pub project_id: i64,
    pub task_id: i64,
    /// The authorized task preview URL.
    pub preview_url: String,
    /// The `routeGeneration` the caller saw when it offered the switch. A row whose generation
    /// moved on since then has a newer claim or edit, and the claim is refused.
    pub observed_generation: Option<u64>,
}

/// Why a claim wrote nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelRouteRefusal {
    /// No single row has this id.
    MissingPanel,
    /// The row is disabled.
    Disabled,
    /// The row is not a hosted panel of this Project, or it has no registered route to restore.
    NotEligible,
    /// The row's `routeGeneration` moved on since the caller observed it.
    Superseded,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PanelRouteClaim {
    /// The row shows the preview; track `owner` to restore it later.
    Claimed {
        settings: OrbitProfileSettings,
        owner: PanelRouteOwner,
    },
    /// Nothing was written.
    Refused(PanelRouteRefusal),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PanelRouteRestore {
    /// The row shows `previousRoute` again and has no owner.
    Restored(OrbitProfileSettings),
    /// The row is missing or disabled. Nothing was written; drop the tracked claim.
    Dropped,
    /// The row no longer carries this claim exactly: a manual edit, a newer claim or a writer that
    /// does not know `routeOwner` changed it. Nothing was written; drop the tracked claim.
    NotOwner,
}

impl ProfilePanelsSection {
    /// The enabled hosted panel with exactly this id whose numeric `orbitProjectId` is
    /// `project_id`. Duplicated ids, other Projects, disabled rows and rows with no registered
    /// route resolve to `None`.
    #[must_use]
    pub fn hosted_panel(&self, panel_id: &str, project_id: i64) -> Option<HostedPanelRoute> {
        let index = self.index(panel_id).ok()??;
        hosted_route(&self.rows[index], project_id).ok()
    }

    /// Every hosted panel [`Self::hosted_panel`] would resolve for `project_id`, in row order.
    #[must_use]
    pub fn hosted_panels(&self, project_id: i64) -> Vec<HostedPanelRoute> {
        self.rows
            .iter()
            .filter_map(|row| hosted_route(row, project_id).ok())
            // A duplicated id names no single row, so none of its copies is offered.
            .filter(|panel| self.index(&panel.panel_id).is_ok())
            .collect()
    }

    /// Each row id with its well-formed `routeOwner`, for reconciling claims after a start or a
    /// reconnect. Rows are listed whether or not they are enabled.
    #[must_use]
    pub fn route_owners(&self) -> Vec<(String, PanelRouteOwner)> {
        self.rows
            .iter()
            .filter_map(|row| {
                let ProfilePanelRow::Known(item) = decode_item(row) else {
                    return None;
                };
                Some((item.id, route_owner(row)?))
            })
            .collect()
    }

    fn claim_route(
        &mut self,
        request: &PanelRouteClaimRequest,
    ) -> ProfileResult<Mutation<ClaimStep>> {
        let refuse = |reason| Ok(Mutation::Skip(ClaimStep::Refused(reason)));
        let expected_origin =
            panel_url_origin(&request.preview_url).ok_or_else(|| invalid("preview url"))?;
        let expected_route = request.preview_url.trim().to_owned();
        let Ok(Some(index)) = self.index(&request.panel_id) else {
            return refuse(PanelRouteRefusal::MissingPanel);
        };
        let row = &mut self.rows[index];
        let route = match hosted_route(row, request.project_id) {
            Ok(route) => route,
            Err(reason) => return refuse(reason),
        };
        if request
            .observed_generation
            .is_some_and(|seen| seen != route.route_generation)
        {
            return refuse(PanelRouteRefusal::Superseded);
        }
        // A claim over a claim that still holds keeps the first route to come back to.
        let previous_route = match &route.route_owner {
            Some(owner) if owner_holds(owner, &route) => owner.previous_route.clone(),
            _ => route.preview_url.clone(),
        };
        let route_generation = route.route_generation.saturating_add(1);
        let owner = PanelRouteOwner {
            task_id: request.task_id,
            route_generation,
            previous_route,
            expected_route: expected_route.clone(),
            expected_origin,
        };
        replace_field(row, "previewUrl", Some(Value::from(expected_route)))?;
        replace_field(row, "routeGeneration", Some(Value::from(route_generation)))?;
        let wire = serde_json::to_value(&owner).map_err(|_| invalid("panels item routeOwner"))?;
        replace_field(row, "routeOwner", Some(wire))?;
        Ok(Mutation::Write(ClaimStep::Claimed(owner)))
    }

    fn restore_route(
        &mut self,
        panel_id: &str,
        claim: &PanelRouteOwner,
    ) -> ProfileResult<Mutation<RestoreStep>> {
        let Ok(Some(index)) = self.index(panel_id) else {
            return Ok(Mutation::Skip(RestoreStep::Dropped));
        };
        let row = &mut self.rows[index];
        let ProfilePanelRow::Known(item) = decode_item(row) else {
            return Ok(Mutation::Skip(RestoreStep::Dropped));
        };
        if !item.enabled {
            return Ok(Mutation::Skip(RestoreStep::Dropped));
        }
        let generation = route_generation(row);
        // Read the route to restore from the row only once it still carries exactly this claim.
        let Some(owner) = route_owner(row).filter(|owner| {
            owner == claim
                && owner.route_generation == generation
                && item.driver.preview_url() == Some(owner.expected_route.as_str())
        }) else {
            return Ok(Mutation::Skip(RestoreStep::NotOwner));
        };
        replace_field(row, "previewUrl", owner.previous_route.map(Value::from))?;
        replace_field(row, "routeOwner", None)?;
        replace_field(
            row,
            "routeGeneration",
            Some(Value::from(generation.saturating_add(1))),
        )?;
        Ok(Mutation::Write(RestoreStep::Restored))
    }
}

enum ClaimStep {
    Claimed(PanelRouteOwner),
    Refused(PanelRouteRefusal),
}

enum RestoreStep {
    Restored,
    Dropped,
    NotOwner,
}

/// An owner holds the row while the row still shows its route at its generation.
fn owner_holds(owner: &PanelRouteOwner, route: &HostedPanelRoute) -> bool {
    owner.route_generation == route.route_generation
        && route.preview_url.as_deref() == Some(owner.expected_route.as_str())
}

fn hosted_route(row: &RawValue, project_id: i64) -> Result<HostedPanelRoute, PanelRouteRefusal> {
    let ProfilePanelRow::Known(item) = decode_item(row) else {
        return Err(PanelRouteRefusal::NotEligible);
    };
    if !item.enabled {
        return Err(PanelRouteRefusal::Disabled);
    }
    if project_id < 1 || row_project_id(row) != Some(project_id) {
        return Err(PanelRouteRefusal::NotEligible);
    }
    let Some(default_url) = item.driver.default_url().map(str::to_owned) else {
        return Err(PanelRouteRefusal::NotEligible);
    };
    let title = item
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&item.id)
        .to_owned();
    Ok(HostedPanelRoute {
        title,
        project_id,
        default_url,
        preview_url: item.driver.preview_url().map(str::to_owned),
        route_generation: route_generation(row),
        route_owner: route_owner(row),
        panel_id: item.id,
    })
}

impl OrbitProfileClient {
    /// Switch a hosted panel to a task's preview and record the task as its route owner, in one
    /// versioned write that keeps every other row and field. Eligibility is checked again on each
    /// reread after a conflict. When conflicts exhaust the retries the result is
    /// [`ProfileError::VersionConflict`] and the route is unchanged.
    pub async fn claim_panel_route(
        &self,
        profile_id: i64,
        request: &PanelRouteClaimRequest,
    ) -> ProfileResult<PanelRouteClaim> {
        let base = self.settings(profile_id).await?;
        let (settings, step) = self
            .mutate_panels(base, |section| section.claim_route(request))
            .await?;
        Ok(match step {
            ClaimStep::Claimed(owner) => PanelRouteClaim::Claimed { settings, owner },
            ClaimStep::Refused(reason) => PanelRouteClaim::Refused(reason),
        })
    }

    /// Put back the route a claim replaced, only while the row still carries exactly that claim
    /// at its current generation and shows the claimed route. When conflicts exhaust the retries
    /// the result is [`ProfileError::VersionConflict`]: keep the claim and try again later.
    pub async fn restore_panel_route(
        &self,
        profile_id: i64,
        panel_id: &str,
        claim: &PanelRouteOwner,
    ) -> ProfileResult<PanelRouteRestore> {
        let base = self.settings(profile_id).await?;
        let (settings, step) = self
            .mutate_panels(base, |section| section.restore_route(panel_id, claim))
            .await?;
        Ok(match step {
            RestoreStep::Restored => PanelRouteRestore::Restored(settings),
            RestoreStep::Dropped => PanelRouteRestore::Dropped,
            RestoreStep::NotOwner => PanelRouteRestore::NotOwner,
        })
    }
}

impl OrbitProfileClient {
    /// Apply a single property edit to the last read settings. On conflict, repeat just that
    /// edit on the latest section. A removed row stays removed (`Ok(None)`).
    pub async fn edit_profile_panel(
        &self,
        base: OrbitProfileSettings,
        id: &str,
        edit: &ProfilePanelEdit,
    ) -> ProfileResult<Option<ProfilePanelsSection>> {
        let saved = self
            .update_panels(base, |section| section.edit(id, edit))
            .await?;
        match saved {
            Some(settings) => settings
                .profile_panels()?
                .map(Some)
                .ok_or_else(|| invalid("saved panels")),
            None => Ok(None),
        }
    }

    /// The desktop also consumes the saved section metadata when adopting a preview route.
    pub async fn set_panel_preview_url(
        &self,
        profile_id: i64,
        panel_id: &str,
        preview_url: Option<String>,
    ) -> ProfileResult<Option<OrbitProfileSettings>> {
        let base = self.settings(profile_id).await?;
        let edit = ProfilePanelEdit::PreviewUrl(preview_url);
        self.update_panels(base, |section| section.edit(panel_id.trim(), &edit))
            .await
    }

    /// Upsert a web descriptor without replacing unrelated properties of an existing row.
    pub async fn upsert_profile_panel(
        &self,
        profile_id: i64,
        panel: OrbitPanelDescriptor,
    ) -> ProfileResult<OrbitProfileSettings> {
        let base = self.settings(profile_id).await?;
        let mut wire = panel_to_wire(&panel);
        wire["driver"] = json!("orbit");
        let wire_json = raw_value(&wire)?;
        if !matches!(decode_item(&wire_json), ProfilePanelRow::Known(_)) {
            return Err(invalid("panels item"));
        }
        let saved = self
            .update_panels(base, |section| {
                let index = section.index(panel.id.trim())?;
                let rows = &mut section.rows;
                if let Some(index) = index {
                    let row = &mut rows[index];
                    let ProfilePanelRow::Known(item) = decode_item(row) else {
                        return Err(invalid("panels item driver"));
                    };
                    let prior = orbit_descriptor(row, &item)
                        .ok_or_else(|| invalid("panels item driver"))?;
                    // Only replace descriptor fields whose projected value actually changed.
                    let before = panel_to_wire(&prior);
                    let keys = [
                        "name",
                        "icon",
                        "url",
                        "previewUrl",
                        "orbitProject",
                        "orbitProjectId",
                        "needsProject",
                        "platforms",
                        "capabilities",
                        "webmcp",
                        "tools",
                    ];
                    let mut update = PanelUpdate::Unchanged;
                    for key in keys {
                        if before.get(key) != wire.get(key) {
                            let value = wire.get(key).cloned();
                            if key == "previewUrl" && before.get("url") == wire.get("url") {
                                if matches!(
                                    edit_preview_url(row, &item.driver, value)?,
                                    PanelUpdate::Unchanged
                                ) {
                                    continue;
                                }
                            } else {
                                replace_field(row, key, value)?;
                                if key == "previewUrl" {
                                    supersede_route(row)?;
                                }
                            }
                            update = PanelUpdate::Patch;
                        }
                    }
                    return Ok(update);
                }
                if rows.len() >= MAX_PROFILE_PANELS {
                    return Err(invalid("panels item limit"));
                }
                rows.push(wire_json.clone());
                Ok(PanelUpdate::Patch)
            })
            .await?;
        saved.ok_or_else(|| invalid("panels"))
    }

    pub async fn remove_profile_panel(
        &self,
        profile_id: i64,
        id: &str,
    ) -> ProfileResult<OrbitProfileSettings> {
        let base = self.settings(profile_id).await?;
        self.update_panels(base, |section| {
            let Some(index) = section.index(id.trim())? else {
                return Ok(PanelUpdate::Unchanged);
            };
            section.rows.remove(index);
            Ok(PanelUpdate::Patch)
        })
        .await?
        .ok_or_else(|| invalid("panels"))
    }

    async fn update_panels(
        &self,
        latest: OrbitProfileSettings,
        apply: impl Fn(&mut ProfilePanelsSection) -> ProfileResult<PanelUpdate>,
    ) -> ProfileResult<Option<OrbitProfileSettings>> {
        let (settings, update) = self
            .mutate_panels(latest, |section| {
                Ok(match apply(section)? {
                    PanelUpdate::Patch => Mutation::Write(PanelUpdate::Patch),
                    other => Mutation::Skip(other),
                })
            })
            .await?;
        Ok(match update {
            PanelUpdate::MissingItem => None,
            PanelUpdate::Patch | PanelUpdate::Unchanged => Some(settings),
        })
    }

    /// Apply `apply` to the latest section and write it with the section's version. On a version
    /// conflict, reread and apply again from scratch, so every predicate `apply` checks is
    /// re-evaluated on the newer section. After [`MAX_CONFLICT_ATTEMPTS`] conflicts, nothing was
    /// written and the result is [`ProfileError::VersionConflict`].
    async fn mutate_panels<T>(
        &self,
        mut latest: OrbitProfileSettings,
        apply: impl Fn(&mut ProfilePanelsSection) -> ProfileResult<Mutation<T>>,
    ) -> ProfileResult<(OrbitProfileSettings, T)> {
        let profile_id = latest.profile_id;
        for attempt in 1..=MAX_CONFLICT_ATTEMPTS {
            let mut section = match latest.profile_panels()? {
                Some(section) => section,
                None => ProfilePanelsSection {
                    fields: IndexMap::from([("schema".into(), raw_value(&SCHEMA)?)]),
                    rows: Vec::new(),
                },
            };
            let outcome = match apply(&mut section)? {
                Mutation::Write(outcome) => outcome,
                Mutation::Skip(outcome) => return Ok((latest, outcome)),
            };
            let value = profile_panels_to_wire(&section)?;
            let meta = latest
                .sections
                .as_ref()
                .ok_or(ProfileError::Unsupported)?
                .get(PANELS_SECTION);
            if latest.document.contains_key(PANELS_SECTION) && meta.is_none() {
                return Err(invalid("panels version"));
            }
            let patch = SectionPatch {
                version: meta.map_or(0, |m| m.version),
                value: Some(value),
            };
            match self
                .send_section_patches(profile_id, BTreeMap::from([(PANELS_SECTION, patch)]))
                .await
            {
                Ok(saved) if saved.profile_id == profile_id => return Ok((saved, outcome)),
                Ok(_) => return Err(invalid("panels profile id")),
                Err(ProfileError::VersionConflict) if attempt < MAX_CONFLICT_ATTEMPTS => {
                    latest = self.settings(profile_id).await?;
                    if latest.profile_id != profile_id {
                        return Err(invalid("panels profile id"));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(ProfileError::VersionConflict)
    }
}

/// What one pass of [`OrbitProfileClient::mutate_panels`] decided.
enum Mutation<T> {
    /// Write the edited section.
    Write(T),
    /// Write nothing.
    Skip(T),
}

#[cfg(test)]
mod tests;
