//! Groups of panels in windows of their own, which belong to no thread, and their saved form.
//!
//! A thread's right panel ([`crate::RightPanelTabs`]) holds one tab per kind. Here every panel is
//! an instance: a group can show Mission Control twice, each at its own route.

use serde::de::DeserializeOwned;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::layout::{
    LINKED_ITEMS_ADDON_ID, RETIRED_PULL_REQUEST_ADDON_ID, RETIRED_TASKS_ADDON_ID, RightPanelTab,
};
use crate::panel_tabs::{PanelOwner, RightPanelTabs, ThreadPanels, stable_hash};
use crate::thread_tabs::{Destination, TabId, TabKind};

/// An id of `$prefix` and `$digits` lowercase hexadecimal digits.
macro_rules! hex_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal, $digits:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// `text` as such an id, or `None` when it has another form.
            #[must_use]
            pub fn parse(text: &str) -> Option<Self> {
                let digits = text.strip_prefix($prefix)?;
                let fits = digits.len() == $digits
                    && digits.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                fits.then(|| Self(text.to_owned()))
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                Self::parse(&text).ok_or(concat!("invalid ", stringify!($name)))
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }
    };
}

/// A [`hex_id`] that is made at random, so no two Macs make the same one.
macro_rules! random_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        hex_id!($(#[$doc])* $name, $prefix, 32);

        impl $name {
            /// One that no Mac has made before.
            #[must_use]
            pub fn random() -> Self {
                Self(format!(concat!($prefix, "{}"), uuid::Uuid::new_v4().simple()))
            }
        }
    };
}

random_id!(
    /// Names one group on any Mac, for as long as it exists: `group-…`.
    WindowGroupId,
    "group-"
);
random_id!(
    /// Names one panel of a group on any Mac, for as long as it exists: `panel-…`.
    WindowPanelId,
    "panel-"
);
random_id!(
    /// The random value a Mac keeps in the saved file. It sets the [`PublicTabId`]s of this Mac
    /// apart from every other Mac's.
    MacSeed,
    ""
);
hex_id!(
    /// How agents address a thread's tab: `tab-…`. A [`TabId`] can be the same on every Mac; this
    /// names one tab of one thread on one Mac, and stays the same as long as the Mac's
    /// [`MacSeed`] does.
    PublicTabId,
    "tab-",
    16
);

impl MacSeed {
    /// The public id of tab `id` in thread `owner` on this Mac.
    #[must_use]
    pub fn public_tab_id(&self, owner: &PanelOwner, id: &TabId) -> PublicTabId {
        // Each part with its length, so no two lists of parts read the same.
        let parts = [&self.0, &owner.environment, &owner.thread, id.as_str()];
        let named = parts.map(|part| format!("{}:{part}", part.len())).concat();
        PublicTabId(format!("tab-{:016x}", stable_hash(&named)))
    }

    /// The open tab `id` names on this Mac, with its thread. `shown` is the shown thread's tabs.
    #[must_use]
    pub fn find_tab(
        &self,
        id: &PublicTabId,
        panels: &ThreadPanels,
        shown: &RightPanelTabs,
    ) -> Option<(PanelOwner, TabId)> {
        panels
            .all_tabs(shown)
            .into_iter()
            .map(|(owner, _, tab)| (owner, tab))
            .find(|(owner, tab)| self.public_tab_id(owner, tab) == *id)
    }
}

/// One panel of a group.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WindowPanel {
    id: WindowPanelId,
    kind: RightPanelTab,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<Destination>,
}

impl WindowPanel {
    fn new(kind: RightPanelTab, destination: Option<Destination>) -> Result<Self, PanelRefused> {
        if !opens_in_window(&kind) {
            return Err(PanelRefused::Kind);
        }
        if !leads_to(&kind, destination.as_ref()) {
            return Err(PanelRefused::Destination);
        }
        Ok(Self {
            id: WindowPanelId::random(),
            kind,
            destination,
        })
    }

    #[must_use]
    pub fn id(&self) -> &WindowPanelId {
        &self.id
    }

    #[must_use]
    pub fn kind(&self) -> &RightPanelTab {
        &self.kind
    }

    /// Where the panel is: a page's address or a web panel's route. `None` when it is nowhere yet,
    /// or somewhere that is not safe to save.
    #[must_use]
    pub fn destination(&self) -> Option<&Destination> {
        self.destination.as_ref()
    }
}

/// Whether a panel of `kind` works without a thread, so a [`WindowGroup`] can hold it.
#[must_use]
pub fn opens_in_window(kind: &RightPanelTab) -> bool {
    match kind {
        RightPanelTab::Browser | RightPanelTab::Database | RightPanelTab::Device => true,
        RightPanelTab::Addon(id) => {
            tab_kind(kind).is_some()
                && ![
                    LINKED_ITEMS_ADDON_ID,
                    RETIRED_PULL_REQUEST_ADDON_ID,
                    RETIRED_TASKS_ADDON_ID,
                ]
                .contains(&id.as_str())
        }
        RightPanelTab::Files
        | RightPanelTab::File
        | RightPanelTab::Diff
        | RightPanelTab::Terminal => false,
    }
}

/// Whether a panel of `kind` can be at `destination`.
fn leads_to(kind: &RightPanelTab, destination: Option<&Destination>) -> bool {
    destination.is_none_or(|place| tab_kind(kind).is_some_and(|kind| place.suits(&kind)))
}

/// `None` for an add-on whose id no configuration allows.
fn tab_kind(kind: &RightPanelTab) -> Option<TabKind> {
    TabKind::parse(&kind.as_serialized_str())
}

/// Why [`WindowGroups`] did not open a panel. Nothing changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelRefused {
    /// Panels of this kind belong to a thread, or their add-on id is none.
    Kind,
    /// A panel of this kind cannot be there.
    Destination,
    /// The group is gone.
    Group,
}

/// How a group's window shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GroupWindowMode {
    #[default]
    Windowed,
    Maximized,
    Fullscreen,
}

/// Where a group's window is, in points from the top left of its display.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupWindowBounds {
    pub mode: GroupWindowMode,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// The display's own id, which it keeps when it is unplugged and comes back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_uuid: Option<String>,
}

/// The panels of one window, in tab order. It always has at least one, and one is active.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowGroup {
    id: WindowGroupId,
    panels: Vec<WindowPanel>,
    /// An index into `panels`, always of one of them.
    active: usize,
    bar_hidden: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<GroupWindowBounds>,
}

impl WindowGroup {
    #[must_use]
    pub fn id(&self) -> &WindowGroupId {
        &self.id
    }

    /// The panels, in tab order.
    #[must_use]
    pub fn panels(&self) -> &[WindowPanel] {
        &self.panels
    }

    /// The panel that shows.
    #[must_use]
    pub fn active(&self) -> &WindowPanel {
        &self.panels[self.active]
    }

    /// Whether the user hid the window's bar.
    #[must_use]
    pub fn bar_hidden(&self) -> bool {
        self.bar_hidden
    }

    /// Where the window was last. `None` until it has been somewhere.
    #[must_use]
    pub fn window(&self) -> Option<&GroupWindowBounds> {
        self.window.as_ref()
    }
}

/// What [`WindowGroups::close`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedPanel {
    pub group: WindowGroupId,
    /// The panel that shows now, if the closed one was active and another is left.
    pub activated: Option<WindowPanelId>,
    /// It was the last panel, so the group is gone and its window closes.
    pub group_ended: bool,
}

/// Every group of panels on this Mac that belongs to no thread, and this Mac's [`MacSeed`].
#[derive(Clone, Debug, PartialEq)]
pub struct WindowGroups {
    seed: MacSeed,
    /// The last used first.
    groups: Vec<WindowGroup>,
}

impl WindowGroups {
    /// The version of the saved form.
    pub const VERSION: u32 = 1;

    /// No groups yet, on the Mac with `seed`: [`MacSeed::random`] where nothing was saved.
    #[must_use]
    pub fn new(seed: MacSeed) -> Self {
        Self {
            seed,
            groups: Vec::new(),
        }
    }

    #[must_use]
    pub fn seed(&self) -> &MacSeed {
        &self.seed
    }

    /// The groups, the last used first.
    #[must_use]
    pub fn groups(&self) -> &[WindowGroup] {
        &self.groups
    }

    #[must_use]
    pub fn group(&self, id: &WindowGroupId) -> Option<&WindowGroup> {
        self.groups.iter().find(|group| group.id == *id)
    }

    /// The group that holds panel `id`.
    #[must_use]
    pub fn group_of(&self, id: &WindowPanelId) -> Option<&WindowGroup> {
        self.place_of(id).map(|(group, _)| &self.groups[group])
    }

    /// Opens a group with one panel, as the last used one. Its panel is its active one.
    ///
    /// # Errors
    ///
    /// The panel is refused, and no group opens.
    pub fn open_group(
        &mut self,
        kind: RightPanelTab,
        destination: Option<Destination>,
    ) -> Result<&WindowGroup, PanelRefused> {
        let group = WindowGroup {
            id: WindowGroupId::random(),
            panels: vec![WindowPanel::new(kind, destination)?],
            active: 0,
            bar_hidden: false,
            window: None,
        };
        self.groups.insert(0, group);
        Ok(&self.groups[0])
    }

    /// Adds a panel at the end of `group` and shows it. Panels of the same kind stay as they are.
    ///
    /// # Errors
    ///
    /// The panel is refused or the group is gone, and nothing changes.
    pub fn open(
        &mut self,
        group: &WindowGroupId,
        kind: RightPanelTab,
        destination: Option<Destination>,
    ) -> Result<WindowPanelId, PanelRefused> {
        let panel = WindowPanel::new(kind, destination)?;
        let group = self.group_mut(group).ok_or(PanelRefused::Group)?;
        let id = panel.id.clone();
        group.active = group.panels.len();
        group.panels.push(panel);
        Ok(id)
    }

    /// Shows panel `id` in its group. `false` when it is not open.
    pub fn select(&mut self, id: &WindowPanelId) -> bool {
        let place = self.place_of(id);
        if let Some((group, panel)) = place {
            self.groups[group].active = panel;
        }
        place.is_some()
    }

    /// Moves panel `id` to `index` in its group, or to the end when `index` is past it. The same
    /// panel stays active. `false` when `id` is not open.
    pub fn move_panel(&mut self, id: &WindowPanelId, index: usize) -> bool {
        let Some((group, from)) = self.place_of(id) else {
            return false;
        };
        let group = &mut self.groups[group];
        let to = index.min(group.panels.len() - 1);
        let panel = group.panels.remove(from);
        group.panels.insert(to, panel);
        group.active = if group.active == from {
            to
        } else {
            let without = group.active - usize::from(from < group.active);
            without + usize::from(to <= without)
        };
        true
    }

    /// Records that panel `id` went to `destination`; `None` for a place that is not safe to save.
    /// `false`, changing nothing, when `id` is not open or its kind cannot be there.
    pub fn navigate(&mut self, id: &WindowPanelId, destination: Option<Destination>) -> bool {
        let Some((group, panel)) = self.place_of(id) else {
            return false;
        };
        let panel = &mut self.groups[group].panels[panel];
        let fits = leads_to(&panel.kind, destination.as_ref());
        if fits {
            panel.destination = destination;
        }
        fits
    }

    /// Closes panel `id`. When it was active, the panel now in its place shows, else the last one.
    /// The last panel takes its group with it. `None` when `id` is not open.
    pub fn close(&mut self, id: &WindowPanelId) -> Option<ClosedPanel> {
        let (at, panel) = self.place_of(id)?;
        let group = &mut self.groups[at];
        let id = group.id.clone();
        group.panels.remove(panel);
        let Some(last) = group.panels.len().checked_sub(1) else {
            self.groups.remove(at);
            return Some(ClosedPanel {
                group: id,
                activated: None,
                group_ended: true,
            });
        };
        let was_active = group.active == panel;
        if panel < group.active {
            group.active -= 1;
        }
        group.active = group.active.min(last);
        Some(ClosedPanel {
            group: id,
            activated: was_active.then(|| group.active().id.clone()),
            group_ended: false,
        })
    }

    /// The user went to the window of group `id`: it is the last used one now. `false` when it is
    /// gone.
    pub fn mark_used(&mut self, id: &WindowGroupId) -> bool {
        let at = self.groups.iter().position(|group| group.id == *id);
        if let Some(at) = at {
            self.groups[..=at].rotate_right(1);
        }
        at.is_some()
    }

    /// Hides or shows the bar of group `id`. `false` when it is gone.
    pub fn set_bar_hidden(&mut self, id: &WindowGroupId, hidden: bool) -> bool {
        let group = self.group_mut(id);
        group.map(|group| group.bar_hidden = hidden).is_some()
    }

    /// Records where the window of group `id` is. `false` when it is gone.
    pub fn set_window(&mut self, id: &WindowGroupId, bounds: GroupWindowBounds) -> bool {
        let group = self.group_mut(id);
        group.map(|group| group.window = Some(bounds)).is_some()
    }

    fn group_mut(&mut self, id: &WindowGroupId) -> Option<&mut WindowGroup> {
        self.groups.iter_mut().find(|group| group.id == *id)
    }

    /// The indexes of panel `id`'s group and of the panel in it.
    fn place_of(&self, id: &WindowPanelId) -> Option<(usize, usize)> {
        self.groups.iter().enumerate().find_map(|(at, group)| {
            let panel = group.panels.iter().position(|panel| panel.id == *id)?;
            Some((at, panel))
        })
    }

    /// The saved form. [`Self::from_json`] reads it back.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads what [`Self::to_json`] wrote; `None` for another version or anything else, which the
    /// caller sets aside.
    ///
    /// What this build does not know or allow drops only itself: a panel, a group, or a detail of
    /// one. The active panel gives way as when it closes, and a group without panels goes. A web
    /// panel that is not registered now stays. Without a usable seed this Mac gets a new one, which
    /// lasts once it is saved.
    #[must_use]
    pub fn from_json(json: &str) -> Option<Self> {
        Self::from_value(&serde_json::from_str(json).ok()?)
    }

    fn from_value(saved: &Value) -> Option<Self> {
        if field::<u32>(saved, "version")? != Self::VERSION {
            return None;
        }
        let mut groups = Self::new(field(saved, "seed").unwrap_or_else(MacSeed::random));
        for group in items(saved, "groups") {
            if let Some(group) = groups.read_group(group) {
                groups.groups.push(group);
            }
        }
        Some(groups)
    }

    /// A saved group. An id that is taken already names nothing here.
    fn read_group(&self, saved: &Value) -> Option<WindowGroup> {
        let id = field(saved, "id").filter(|id| self.group(id).is_none())?;
        let saved_active = field(saved, "active").unwrap_or(0);
        let mut active = 0;
        let mut panels: Vec<WindowPanel> = Vec::new();
        for (index, panel) in items(saved, "panels").iter().enumerate() {
            if index == saved_active {
                active = panels.len();
            }
            let panel = read_panel(panel).filter(|panel| {
                self.place_of(&panel.id).is_none() && panels.iter().all(|p| p.id != panel.id)
            });
            panels.extend(panel);
        }
        Some(WindowGroup {
            id,
            active: active.min(panels.len().checked_sub(1)?),
            panels,
            bar_hidden: field(saved, "barHidden").unwrap_or_default(),
            window: saved.get("window").and_then(read_bounds),
        })
    }
}

impl Serialize for WindowGroups {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut saved = serializer.serialize_struct("WindowGroups", 3)?;
        saved.serialize_field("version", &Self::VERSION)?;
        saved.serialize_field("seed", &self.seed)?;
        saved.serialize_field("groups", &self.groups)?;
        saved.end()
    }
}

/// Reads as [`WindowGroups::from_json`] does: only another version is an error.
impl<'de> Deserialize<'de> for WindowGroups {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::from_value(&Value::deserialize(deserializer)?)
            .ok_or_else(|| serde::de::Error::custom("panel windows of another version"))
    }
}

fn read_panel(saved: &Value) -> Option<WindowPanel> {
    // The retired pull request tab belonged to a thread. There it reads as Mission Control, which a
    // group may hold, so it is refused here by its name.
    if RightPanelTab::names_retired_pull_requests(saved.get("kind")?.as_str()?) {
        return None;
    }
    let kind = field(saved, "kind").filter(opens_in_window)?;
    let destination = field(saved, "destination").filter(|place| leads_to(&kind, Some(place)));
    Some(WindowPanel {
        id: field(saved, "id")?,
        kind,
        destination,
    })
}

fn read_bounds(saved: &Value) -> Option<GroupWindowBounds> {
    let number = |name| field::<f32>(saved, name).filter(|number| number.is_finite());
    Some(GroupWindowBounds {
        mode: field(saved, "mode").unwrap_or_default(),
        x: number("x")?,
        y: number("y")?,
        width: number("width")?,
        height: number("height")?,
        display_uuid: field(saved, "displayUuid"),
    })
}

/// Field `name` of `saved`, when this build can read it.
fn field<T: DeserializeOwned>(saved: &Value, name: &str) -> Option<T> {
    T::deserialize(saved.get(name)?).ok()
}

/// The list `name` of `saved`, empty when there is none.
fn items<'a>(saved: &'a Value, name: &str) -> &'a [Value] {
    saved
        .get(name)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::layout::{API_ADDON_ID, MCP_ADDON_ID, MISSION_CONTROL_ADDON_ID, PanelSurface};
    use crate::{OrbitDocumentRef, ThreadPanel};

    fn addon(id: &str) -> RightPanelTab {
        RightPanelTab::Addon(id.to_owned())
    }

    fn page(url: &str) -> Option<Destination> {
        Some(Destination::url(url).expect("a safe address"))
    }

    fn route(route: &str) -> Option<Destination> {
        Some(Destination::route(route).expect("a safe route"))
    }

    fn empty() -> WindowGroups {
        WindowGroups::new(MacSeed::random())
    }

    /// One group with a Browser panel for each of `pages`, and the panels' ids.
    fn browsers(pages: usize) -> (WindowGroups, WindowGroupId, Vec<WindowPanelId>) {
        let mut groups = empty();
        let group = groups
            .open_group(RightPanelTab::Browser, None)
            .expect("opens");
        let (group, mut ids) = (group.id().clone(), vec![group.active().id().clone()]);
        for _ in 1..pages {
            ids.push(
                groups
                    .open(&group, RightPanelTab::Browser, None)
                    .expect("opens"),
            );
        }
        (groups, group, ids)
    }

    fn panel_ids(group: &WindowGroup) -> Vec<WindowPanelId> {
        group.panels().iter().map(|p| p.id().clone()).collect()
    }

    #[test]
    fn window_groups_hold_instances_not_kinds() {
        let mut groups = empty();
        let mission_control = || addon(MISSION_CONTROL_ADDON_ID);
        let group = groups
            .open_group(mission_control(), route("/tasks"))
            .expect("opens");
        let (group, tasks) = (group.id().clone(), group.active().id().clone());
        let mut open = |kind, place| groups.open(&group, kind, place).expect("opens");
        let insights = open(mission_control(), route("/insights"));
        let first = open(RightPanelTab::Browser, page("https://a.test/"));
        let second = open(RightPanelTab::Browser, page("https://b.test/"));
        let ids = [&tasks, &insights, &first, &second];
        let distinct: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(distinct.len(), 4);
        assert!(ids.iter().all(|id| id.as_str().starts_with("panel-")));
        assert!(group.as_str().starts_with("group-"));

        let shown = |groups: &WindowGroups| groups.groups()[0].active().id().clone();
        let order = |groups: &WindowGroups| panel_ids(&groups.groups()[0]);
        // A new panel comes at the end and shows.
        assert_eq!(order(&groups), ids.map(Clone::clone));
        assert_eq!(shown(&groups), second);

        // Moving and selecting one leaves the others, and the active one stays active.
        assert!(groups.move_panel(&tasks, 2));
        assert_eq!(
            order(&groups),
            [&insights, &first, &tasks, &second].map(Clone::clone)
        );
        assert_eq!(shown(&groups), second);
        assert!(groups.move_panel(&second, 0));
        assert!(groups.move_panel(&first, usize::MAX));
        assert_eq!(
            order(&groups),
            [&second, &insights, &tasks, &first].map(Clone::clone)
        );
        assert_eq!(shown(&groups), second);
        assert!(groups.select(&insights));
        assert_eq!(shown(&groups), insights);

        // One Mission Control goes elsewhere and the other stays where it was.
        assert!(groups.navigate(&insights, route("/insights/9")));
        assert!(!groups.navigate(&insights, page("https://a.test/")));
        let place = |groups: &WindowGroups, id: &WindowPanelId| {
            let panels = groups.group_of(id).expect("open").panels();
            let panel = panels.iter().find(|p| p.id() == id).expect("open");
            panel.destination().cloned()
        };
        assert_eq!(place(&groups, &insights), route("/insights/9"));
        assert_eq!(place(&groups, &tasks), route("/tasks"));

        // Closing another one leaves the active one.
        let closed = |activated: Option<&WindowPanelId>, group_ended| {
            Some(ClosedPanel {
                group: group.clone(),
                activated: activated.cloned(),
                group_ended,
            })
        };
        assert_eq!(groups.close(&second), closed(None, false));
        assert_eq!(shown(&groups), insights);
        // Closing the active one shows the one now in its place, or the last.
        assert_eq!(groups.close(&insights), closed(Some(&tasks), false));
        assert!(groups.select(&first));
        assert_eq!(groups.close(&first), closed(Some(&tasks), false));
        assert_eq!(order(&groups), std::slice::from_ref(&tasks));
        // Closing the last ends the group.
        assert_eq!(groups.close(&tasks), closed(None, true));
        assert!(groups.groups().is_empty());

        assert_eq!(groups.close(&tasks), None);
        assert!(!groups.select(&tasks) && !groups.move_panel(&tasks, 0));
        assert_eq!(
            groups.open(&group, RightPanelTab::Browser, None),
            Err(PanelRefused::Group)
        );
    }

    #[test]
    fn window_groups_keep_the_active_panel_through_every_move_and_close() {
        for active in 0..4 {
            for at in 0..4 {
                for to in 0..5 {
                    let (mut groups, group, ids) = browsers(4);
                    groups.select(&ids[active]);
                    groups.move_panel(&ids[at], to);
                    let group = groups.group(&group).expect("open");
                    assert_eq!(group.active().id(), &ids[active], "{active} {at} {to}");
                    assert_eq!(group.panels()[to.min(3)].id(), &ids[at]);
                }
                let (mut groups, group, mut ids) = browsers(4);
                groups.select(&ids[active]);
                groups.close(&ids[at]);
                let shown = ids[active].clone();
                ids.remove(at);
                let expected = if at == active {
                    ids[at.min(2)].clone()
                } else {
                    shown
                };
                let group = groups.group(&group).expect("open");
                assert_eq!(group.active().id(), &expected, "{active} {at}");
            }
        }
    }

    #[test]
    fn window_groups_know_the_order_they_were_last_used_in() {
        let mut groups = empty();
        let mut open = || {
            let group = groups.open_group(RightPanelTab::Database, None);
            group.expect("opens").id().clone()
        };
        let (a, b, c) = (open(), open(), open());
        let order = |groups: &WindowGroups| -> Vec<_> {
            groups.groups().iter().map(|g| g.id().clone()).collect()
        };
        assert_eq!(order(&groups), [c.clone(), b.clone(), a.clone()]);
        assert!(groups.mark_used(&a));
        assert_eq!(order(&groups), [a.clone(), c.clone(), b.clone()]);
        assert!(groups.mark_used(&c));
        assert_eq!(order(&groups), [c, a, b]);
        assert!(!groups.mark_used(&WindowGroupId::random()));
    }

    /// Every kind a group refuses.
    fn refused_kinds() -> Vec<RightPanelTab> {
        let document = OrbitDocumentRef::new("docs", 7).expect("a document");
        vec![
            RightPanelTab::Terminal,
            RightPanelTab::Files,
            RightPanelTab::File,
            PanelSurface::File("src/main.rs".to_owned()).kind(),
            PanelSurface::OrbitDocument(document).kind(),
            RightPanelTab::Diff,
            addon(LINKED_ITEMS_ADDON_ID),
            addon(RETIRED_PULL_REQUEST_ADDON_ID),
            addon(RETIRED_TASKS_ADDON_ID),
            addon(""),
            addon("Linked-Items-Addon"),
        ]
    }

    #[test]
    fn window_groups_refuse_thread_panels() {
        let (mut groups, group, _) = browsers(2);
        let before = groups.clone();
        for kind in refused_kinds() {
            assert_eq!(
                groups.open(&group, kind.clone(), None),
                Err(PanelRefused::Kind),
                "{kind:?}"
            );
            assert_eq!(
                groups.open_group(kind.clone(), None),
                Err(PanelRefused::Kind),
                "{kind:?}"
            );
        }
        // Nor can a panel be where its kind never is.
        assert_eq!(
            groups.open(&group, RightPanelTab::Database, page("https://a.test/")),
            Err(PanelRefused::Destination)
        );
        assert_eq!(groups, before);

        for kind in [
            RightPanelTab::Browser,
            RightPanelTab::Database,
            RightPanelTab::Device,
            addon(MCP_ADDON_ID),
            addon(API_ADDON_ID),
            addon(MISSION_CONTROL_ADDON_ID),
            addon("someones-own-panel"),
        ] {
            assert!(groups.open(&group, kind.clone(), None).is_ok(), "{kind:?}");
        }
    }

    #[test]
    fn saved_window_groups_round_trip() {
        let mut groups = empty();
        let first = groups.open_group(RightPanelTab::Browser, page("https://a.test/docs?page=2"));
        let first = first.expect("opens").id().clone();
        let shown = groups
            .open(&first, addon("not-registered-now"), route("/board"))
            .expect("opens");
        groups
            .open(&first, RightPanelTab::Device, None)
            .expect("opens");
        groups.select(&shown);
        groups.set_bar_hidden(&first, true);
        let bounds = GroupWindowBounds {
            mode: GroupWindowMode::Fullscreen,
            x: -12.5,
            y: 40.0,
            width: 900.0,
            height: 640.25,
            display_uuid: Some("display-2".to_owned()),
        };
        groups.set_window(&first, bounds.clone());
        let second = groups.open_group(addon(MISSION_CONTROL_ADDON_ID), route("/tasks"));
        let second = second.expect("opens").id().clone();
        groups.mark_used(&first);

        let json = groups.to_json();
        let read = WindowGroups::from_json(&json).expect("reads back");
        assert_eq!(read, groups);
        assert_eq!(read.to_json(), json);
        assert_eq!(read.seed(), groups.seed());
        let [a, b] = read.groups() else {
            panic!("two groups")
        };
        assert_eq!((a.id(), b.id()), (&first, &second));
        assert_eq!(a.active().id(), &shown);
        assert_eq!(a.active().kind(), &addon("not-registered-now"));
        assert_eq!(a.active().destination().cloned(), route("/board"));
        assert_eq!(
            a.panels()[0].destination().cloned(),
            page("https://a.test/docs?page=2")
        );
        assert_eq!((a.bar_hidden(), a.window()), (true, Some(&bounds)));
        assert_eq!((b.bar_hidden(), b.window()), (false, None));
        // The form other builds read.
        let form: Value = serde_json::from_str(&json).expect("JSON");
        assert_eq!(form["version"], 1);
        assert_eq!(form["groups"][0]["active"], 1);
        assert_eq!(
            form["groups"][1]["panels"][0],
            json!({
                "id": b.active().id().as_str(),
                "kind": "addon:orbit",
                "destination": {"type": "route", "route": "/tasks"},
            })
        );
    }

    fn saved_panel(kind: &str) -> Value {
        json!({"id": WindowPanelId::random().as_str(), "kind": kind})
    }

    fn saved_group(panels: &[Value], active: usize) -> Value {
        json!({
            "id": WindowGroupId::random().as_str(),
            "panels": panels,
            "active": active,
            "barHidden": false,
        })
    }

    fn read(groups: &[Value]) -> WindowGroups {
        let saved = json!({"version": 1, "seed": MacSeed::random().as_str(), "groups": groups});
        WindowGroups::from_json(&saved.to_string()).expect("reads")
    }

    #[test]
    fn saved_window_groups_drop_only_what_this_build_does_not_know() {
        let good = saved_panel("browser");
        let other = saved_panel("addon:mcp-addon");
        let mut broken = vec![
            saved_panel("hologram"),
            json!({"id": "panel-1", "kind": "browser"}),
            json!({"kind": "browser"}),
            json!({"id": WindowPanelId::random().as_str()}),
            json!("panel"),
            json!(null),
            saved_panel("pull-request"),
            saved_panel("pull-requests"),
            // The same panel twice.
            good.clone(),
        ];
        broken.extend(
            refused_kinds()
                .iter()
                .map(|kind| saved_panel(&kind.as_serialized_str())),
        );
        for bad in &broken {
            let groups = read(&[saved_group(&[good.clone(), bad.clone(), other.clone()], 2)]);
            let [group] = groups.groups() else {
                panic!("{bad} dropped the group")
            };
            let ids: Vec<_> = group.panels().iter().map(|p| p.id().as_str()).collect();
            assert_eq!(ids, [&good["id"], &other["id"]], "{bad}");
            assert_eq!(group.active().id().as_str(), other["id"], "{bad}");
            // The dropped one was active: the panel now in its place shows, or the last.
            let groups = read(&[saved_group(&[good.clone(), bad.clone(), other.clone()], 1)]);
            assert_eq!(groups.groups()[0].active().id().as_str(), other["id"]);
            let groups = read(&[saved_group(&[good.clone(), bad.clone()], 1)]);
            assert_eq!(groups.groups()[0].active().id().as_str(), good["id"]);
        }

        // A group that cannot be read, or has no panel left, goes alone.
        let whole = saved_group(std::slice::from_ref(&good), 0);
        for bad in [
            json!(7),
            json!({"id": "window-1", "panels": [other]}),
            json!({"panels": [other]}),
            json!({"id": WindowGroupId::random().as_str(), "panels": "none"}),
            saved_group(&[], 0),
            saved_group(&broken[..3], 1),
            whole.clone(),
        ] {
            let groups = read(&[
                whole.clone(),
                bad.clone(),
                saved_group(std::slice::from_ref(&other), 0),
            ]);
            let ids: Vec<_> = groups
                .groups()
                .iter()
                .map(|g| g.active().id().as_str())
                .collect();
            assert_eq!(ids, [&good["id"], &other["id"]], "{bad}");
        }
    }

    #[test]
    fn saved_window_groups_drop_a_broken_detail_and_keep_its_group() {
        let mut panel = saved_panel("browser");
        panel["destination"] = json!({"type": "url", "url": "https://a.test/?token=synthetic"});
        let mut group = saved_group(&[panel, saved_panel("database")], 99);
        group["barHidden"] = json!("yes");
        group["window"] = json!({"x": 1.0, "y": 2.0, "width": null, "height": 4.0});
        let groups = read(std::slice::from_ref(&group));
        let read_group = &groups.groups()[0];
        assert_eq!(read_group.panels().len(), 2);
        assert_eq!(read_group.panels()[0].destination(), None);
        assert!(!groups.to_json().contains("synthetic"));
        assert_eq!(
            (read_group.bar_hidden(), read_group.window()),
            (false, None)
        );

        group["window"] = json!({"mode": "tiled", "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0,
            "displayUuid": 5});
        let expected = GroupWindowBounds {
            mode: GroupWindowMode::Windowed,
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
            display_uuid: None,
        };
        assert_eq!(read(&[group]).groups()[0].window(), Some(&expected));

        // Without its seed the Mac gets a new one and keeps its groups.
        let saved = json!({"version": 1, "seed": "short",
            "groups": [saved_group(&[saved_panel("device")], 0)]});
        let groups = WindowGroups::from_json(&saved.to_string()).expect("reads");
        assert_eq!(groups.groups().len(), 1);
        assert!(MacSeed::parse(groups.seed().as_str()).is_some());
    }

    #[test]
    fn saved_window_groups_of_another_version_read_as_nothing() {
        let (groups, ..) = browsers(1);
        let json = groups.to_json();
        let mut newer: Value = serde_json::from_str(&json).expect("JSON");
        newer["version"] = json!(2);
        let mut unversioned = newer.clone();
        unversioned
            .as_object_mut()
            .expect("object")
            .remove("version");
        for other in [
            newer.to_string(),
            unversioned.to_string(),
            json[..json.len() - 1].to_owned(),
            String::new(),
            "null".to_owned(),
            "[1]".to_owned(),
            "groups".to_owned(),
        ] {
            assert_eq!(WindowGroups::from_json(&other), None, "{other}");
        }
    }

    #[test]
    fn public_tab_ids_name_one_tab_on_one_mac() {
        let groups = empty();
        let (here, other_mac) = (groups.seed(), MacSeed::random());
        let owner = PanelOwner::new("env", "thread");
        let mut panels = ThreadPanels::default();
        let mut shown = ThreadPanel::default();
        panels.switch(Some(owner.clone()), &mut shown);
        shown.tabs.open(RightPanelTab::Files);
        shown.tabs.open(RightPanelTab::Browser);
        let tabs = &mut shown.tabs;
        let elsewhere = [
            PanelOwner::new("env", "other-thread"),
            PanelOwner::new("other-env", "thread"),
            // The same letters, split elsewhere.
            PanelOwner::new("envt", "hread"),
        ];
        for owner in &elsewhere {
            panels.prepare(owner, RightPanelTab::Files, tabs);
        }
        let files = TabId::new("files").expect("an id");
        let public = here.public_tab_id(&owner, &files);

        let read = WindowGroups::from_json(&groups.to_json()).expect("reads");
        assert_eq!(read.seed().public_tab_id(&owner, &files), public);
        assert_ne!(other_mac.public_tab_id(&owner, &files), public);
        for owner in &elsewhere {
            assert_ne!(here.public_tab_id(owner, &files), public, "{owner:?}");
        }
        // The id stays what it was in earlier builds.
        let fixed = MacSeed::parse("00112233445566778899aabbccddeeff").expect("a seed");
        assert_eq!(
            fixed.public_tab_id(&owner, &files).as_str(),
            "tab-d3420098e63d57cc"
        );

        let open = panels.all_tabs(tabs);
        assert_eq!(open.len(), 5);
        for (owner, _, tab) in open {
            let id = here.public_tab_id(&owner, &tab);
            assert_eq!(
                here.find_tab(&id, &panels, tabs),
                Some((owner.clone(), tab.clone()))
            );
            let foreign = other_mac.public_tab_id(&owner, &tab);
            assert_eq!(here.find_tab(&foreign, &panels, tabs), None);
            assert_eq!(PublicTabId::parse(id.as_str()), Some(id.clone()));
            assert_eq!(WindowGroupId::parse(id.as_str()), None);
            assert_eq!(WindowPanelId::parse(id.as_str()), None);
        }
        assert_eq!(PublicTabId::parse(WindowPanelId::random().as_str()), None);
        assert_eq!(PublicTabId::parse(files.as_str()), None);
    }
}
