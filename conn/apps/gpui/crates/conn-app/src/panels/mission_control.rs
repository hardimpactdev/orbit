//! Mission Control: the one Mac destination for Work (the registered `tasks-addon` web panel)
//! and Fleet (a native GPUI view of the authorized Hub Node and Instance inventory).
//!
//! Mission Control is the canonical [`conn_state::RightPanelTab::Tasks`] surface, so saved
//! layouts, the `K` shortcut, `open_task` routes and legacy `addon:tasks-addon` tabs all land
//! here. Switching to Fleet hides the Work page without dropping it, so the board, its route
//! and the selected task are still there on the way back.
//!
//! Fleet only reads: it shows every Instance record the Hub lists for this caller (awake,
//! sleeping, unavailable and Station-less) by its stable Hub ID. Selecting a row never
//! connects to, wakes or changes the Instance.
//!
//! Work also shows a task agent the user opened from a task page inline, in place of the page
//! ([`TaskAgentPresentation`]): a Back strip (`Tasks / #id / agent`) over Commander's read-only
//! [`ChatView`], Hub's history notice or the refusal that ended it. The page stays mounted and
//! hidden underneath, so its route is still there on the way back.

use std::collections::BTreeMap;
use std::rc::Rc;

use conn_desktop::orbit::OrbitFleet;
use conn_desktop::orbit::fleet::{OrbitFleetInstance, OrbitInstanceAvailability};
use conn_desktop::orbit::tasks::PowerState;
use conn_theme::Tokens;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Entity, FontWeight, Hsla, Role, TestSupportExt as _, Window, div, px,
};

use crate::a11y::ConnA11yExt as _;
use crate::chat::ChatView;
use crate::panels::chrome::{UI_LINE_HEIGHT_PX, UI_TEXT_PX};
use crate::panels::color::to_hsla;
use crate::panels::header::superhero_icon;

const PAD_X_PX: f32 = 12.0;
const BAR_HEIGHT_PX: f32 = 44.0;
const ROW_HEIGHT_PX: f32 = 44.0;
const DOT_PX: f32 = 8.0;

/// The two sections of Mission Control.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MissionControlSection {
    /// The registered `tasks-addon` board and task pages.
    #[default]
    Work,
    /// The native Fleet inventory.
    Fleet,
}

impl MissionControlSection {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Work => "Work",
            Self::Fleet => "Fleet",
        }
    }

    fn slug(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Fleet => "fleet",
        }
    }
}

/// One Orbit Node in the Fleet view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FleetNodeRow {
    pub(crate) name: String,
    /// The registry's `online` flag; `None` for a Node known only by its Instances.
    pub(crate) online: Option<bool>,
    /// Whether the Node runs a host Conn Station the Hub lists.
    pub(crate) station: bool,
}

/// A Node and the Instance records it hosts. `node == None` holds records with no Node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FleetGroup {
    pub(crate) node: Option<FleetNodeRow>,
    pub(crate) instances: Vec<OrbitFleetInstance>,
}

/// The Fleet view's model, rebuilt from each Hub inventory read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MissionControlFleet {
    /// True once a complete Hub inventory has been read.
    pub(crate) loaded: bool,
    pub(crate) groups: Vec<FleetGroup>,
}

impl MissionControlFleet {
    /// Groups the Hub inventory by Node: registry Nodes, Conn Station Nodes and Nodes named only
    /// by an Instance, alphabetically, then records without a Node.
    #[must_use]
    pub(crate) fn from_fleet(fleet: &OrbitFleet) -> Self {
        fn node<'a>(
            nodes: &'a mut BTreeMap<String, FleetNodeRow>,
            name: &str,
        ) -> &'a mut FleetNodeRow {
            nodes
                .entry(name.to_ascii_lowercase())
                .or_insert_with(|| FleetNodeRow {
                    name: name.to_owned(),
                    online: None,
                    station: false,
                })
        }
        let mut nodes: BTreeMap<String, FleetNodeRow> = BTreeMap::new();
        for registry in &fleet.registry_nodes {
            node(&mut nodes, &registry.name).online = Some(registry.online);
        }
        for target in &fleet.nodes {
            if let Some(name) = target.node_name() {
                node(&mut nodes, name).station = true;
            }
        }
        let mut by_node: BTreeMap<String, Vec<OrbitFleetInstance>> = BTreeMap::new();
        let mut unassigned = Vec::new();
        for record in &fleet.inventory {
            match record
                .node_name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                Some(name) => {
                    node(&mut nodes, name);
                    by_node
                        .entry(name.to_ascii_lowercase())
                        .or_default()
                        .push(record.clone());
                }
                None => unassigned.push(record.clone()),
            }
        }
        let mut groups: Vec<FleetGroup> = nodes
            .into_iter()
            .map(|(key, node)| FleetGroup {
                node: Some(node),
                instances: by_node.remove(&key).unwrap_or_default(),
            })
            .collect();
        if !unassigned.is_empty() {
            groups.push(FleetGroup {
                node: None,
                instances: unassigned,
            });
        }
        Self {
            loaded: fleet.instance_environment_ids.is_some(),
            groups,
        }
    }

    /// The record of Hub Instance `instance_id`.
    #[must_use]
    pub(crate) fn instance(&self, instance_id: i64) -> Option<&OrbitFleetInstance> {
        self.groups
            .iter()
            .flat_map(|group| group.instances.iter())
            .find(|record| record.instance_id == instance_id)
    }

    /// Every Instance record, in display order.
    #[cfg(test)]
    pub(crate) fn instances(&self) -> impl Iterator<Item = &OrbitFleetInstance> {
        self.groups.iter().flat_map(|group| group.instances.iter())
    }
}

/// The accessible description of an Instance row: state, Node and Hub ID.
#[must_use]
pub(crate) fn instance_description(record: &OrbitFleetInstance) -> String {
    let mut parts = vec![record.availability.label().to_owned()];
    if let Some(node) = &record.node_name {
        parts.push(format!("on {node}"));
    }
    parts.push(format!("Hub #{}", record.instance_id));
    parts.join(" · ")
}

fn availability_color(tokens: &Tokens, availability: OrbitInstanceAvailability) -> Hsla {
    to_hsla(match availability {
        OrbitInstanceAvailability::Awake => tokens.success,
        OrbitInstanceAvailability::Sleeping => tokens.info,
        OrbitInstanceAvailability::Unavailable => tokens.destructive,
        OrbitInstanceAvailability::NoStation => tokens.warning,
    })
}

/// The `Work | Fleet` switch at the top of Mission Control.
pub(super) fn render_section_bar(
    tokens: &Tokens,
    active: MissionControlSection,
    on_select: Rc<dyn Fn(MissionControlSection, &mut Window, &mut App)>,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let divider = to_hsla(tokens.shell_divider);
    let selected_bg = to_hsla(tokens.shell_control_raised);
    let hover = to_hsla(tokens.shell_highlight);
    let mut segments = h_flex()
        .id("mission-control-sections")
        .a11y(
            Role::TabList,
            "panel.mission-control.sections",
            "Mission Control",
        )
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded_full()
        .bg(to_hsla(tokens.shell_control));
    for section in [MissionControlSection::Work, MissionControlSection::Fleet] {
        let selected = section == active;
        let on_select = Rc::clone(&on_select);
        segments = segments.child(
            div()
                .id(("mission-control-section", section as usize))
                .a11y_tab(
                    format!("panel.mission-control.section.{}", section.slug()),
                    section.label(),
                    selected,
                )
                .test_support()
                .tab_index(0)
                .h(px(28.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .rounded_full()
                .cursor_pointer()
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(if selected { fg } else { muted })
                .when(selected, |el| el.bg(selected_bg))
                .when(!selected, |el| el.hover(move |s| s.bg(hover)))
                .on_click(move |_, window, cx| on_select(section, window, cx))
                .child(section.label()),
        );
    }
    h_flex()
        .id("mission-control-bar")
        .a11y_group("panel.mission-control.bar", "Mission Control sections")
        .w_full()
        .h(px(BAR_HEIGHT_PX))
        .flex_shrink_0()
        .items_center()
        .px(px(PAD_X_PX))
        .border_b_1()
        .border_color(divider)
        .child(segments)
        .into_any_element()
}

/// What Fleet says about Hub Instance `instance_id`, which a page asked it to show
/// (`openFleetInstance`) but the inventory does not list: still loading, or not shared.
#[must_use]
pub(crate) fn requested_instance_notice(fleet: &MissionControlFleet, instance_id: i64) -> String {
    if fleet.loaded {
        format!("Instance #{instance_id} isn't in your Fleet.")
    } else {
        format!("Looking for Instance #{instance_id}…")
    }
}

/// The native Fleet view. `on_select` only changes which record is highlighted. `requested` is
/// an Instance a page asked for that the inventory does not list.
pub(super) fn render_fleet(
    tokens: &Tokens,
    fleet: &MissionControlFleet,
    selected: Option<i64>,
    requested: Option<i64>,
    on_select: Rc<dyn Fn(i64, &mut Window, &mut App)>,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let divider = to_hsla(tokens.shell_divider);
    let hover = to_hsla(tokens.shell_highlight);
    let selected_bg = to_hsla(tokens.sidebar_row_selected);

    let notice = |ax_id: &'static str, text: &'static str| {
        div()
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id(ax_id)
                    .a11y(Role::Status, ax_id, text)
                    .test_support()
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(text),
            )
            .into_any_element()
    };
    let requested_banner = requested.map(|id| {
        let text = requested_instance_notice(fleet, id);
        div()
            .id("mission-control-fleet-requested")
            .a11y(
                Role::Status,
                "panel.mission-control.fleet.requested",
                text.clone(),
            )
            .test_support()
            .w_full()
            .flex_shrink_0()
            .px(px(PAD_X_PX))
            .py(px(8.0))
            .border_b_1()
            .border_color(divider)
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(muted)
            .child(text)
            .into_any_element()
    });
    let with_banner = |body: AnyElement| {
        v_flex()
            .size_full()
            .min_h_0()
            .children(requested_banner)
            .child(body)
            .into_any_element()
    };
    if !fleet.loaded && fleet.groups.is_empty() {
        return with_banner(notice(
            "panel.mission-control.fleet.loading",
            "Loading the Fleet…",
        ));
    }
    if fleet.groups.is_empty() {
        return with_banner(notice(
            "panel.mission-control.fleet.empty",
            "No Nodes or Instances are shared with you.",
        ));
    }

    let mut list = v_flex()
        .id("mission-control-fleet-list")
        .a11y_region("panel.mission-control.fleet", "Fleet")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .py(px(6.0));
    for (index, group) in fleet.groups.iter().enumerate() {
        let (name, detail, ax) = match &group.node {
            Some(node) => {
                let mut detail = Vec::new();
                match node.online {
                    Some(true) => detail.push("online"),
                    Some(false) => detail.push("offline"),
                    None => {}
                }
                if node.station {
                    detail.push("Conn Station");
                }
                (
                    node.name.clone(),
                    detail.join(" · "),
                    format!("panel.mission-control.fleet.node.{}", node.name),
                )
            }
            None => (
                "No Node".to_owned(),
                String::new(),
                "panel.mission-control.fleet.node.none".to_owned(),
            ),
        };
        let mut section = v_flex()
            .id(("mission-control-fleet-node", index))
            .a11y_group(ax, name.clone())
            .test_support()
            .w_full()
            .child(
                h_flex()
                    .h(px(32.0))
                    .px(px(PAD_X_PX))
                    .gap(px(8.0))
                    .items_center()
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .child(superhero_icon("superhero/server.svg", 16.0, muted))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(name),
                    )
                    .when(!detail.is_empty(), |el| {
                        el.child(div().truncate().text_color(muted).child(detail))
                    }),
            );
        if group.instances.is_empty() {
            section = section.child(
                div()
                    .px(px(PAD_X_PX + 24.0))
                    .pb(px(6.0))
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(muted.opacity(0.8))
                    .child("No Instances"),
            );
        }
        for record in &group.instances {
            let id = record.instance_id;
            let is_selected = selected == Some(id);
            let on_select = Rc::clone(&on_select);
            let title = record.display_title();
            section = section.child(
                h_flex()
                    .id(("mission-control-fleet-instance", id as u64 as usize))
                    .a11y_desc(
                        Role::Button,
                        format!("panel.mission-control.fleet.instance.{id}"),
                        title.clone(),
                        instance_description(record),
                    )
                    .test_support()
                    .aria_selected(is_selected)
                    .tab_index(0)
                    .w_full()
                    .h(px(ROW_HEIGHT_PX))
                    .pl(px(PAD_X_PX + 24.0))
                    .pr(px(PAD_X_PX))
                    .gap(px(8.0))
                    .items_center()
                    .cursor_pointer()
                    .when(is_selected, |el| el.bg(selected_bg))
                    .when(!is_selected, |el| el.hover(move |s| s.bg(hover)))
                    .on_click(move |_, window, cx| on_select(id, window, cx))
                    .child(
                        div()
                            .size(px(DOT_PX))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(availability_color(tokens, record.availability)),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .text_size(px(UI_TEXT_PX))
                            .line_height(px(UI_LINE_HEIGHT_PX))
                            .child(div().truncate().text_color(fg).child(title))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .line_height(px(16.0))
                                    .text_color(muted)
                                    .child(record.availability.label()),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(12.0))
                            .text_color(muted)
                            .child(format!("#{id}")),
                    ),
            );
        }
        list = list.child(section);
    }

    let detail = selected
        .and_then(|id| fleet.instance(id))
        .map(|record| render_instance_detail(tokens, record));
    with_banner(
        v_flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .child(list)
            .when_some(detail, |el, detail| {
                el.child(
                    div()
                        .w_full()
                        .border_t_1()
                        .border_color(divider)
                        .child(detail),
                )
            })
            .into_any_element(),
    )
}

fn render_instance_detail(tokens: &Tokens, record: &OrbitFleetInstance) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let power = match record.power_state {
        Some(PowerState::Running) => "awake",
        Some(PowerState::Stopped) => "asleep",
        None => "unknown",
    };
    let rows = [
        ("Hub ID", format!("#{}", record.instance_id)),
        (
            "Node",
            record.node_name.clone().unwrap_or_else(|| "—".to_owned()),
        ),
        ("Status", record.status.clone()),
        ("Power", power.to_owned()),
        (
            "Station",
            record
                .environment_id
                .clone()
                .unwrap_or_else(|| "none".to_owned()),
        ),
    ];
    let mut card = v_flex()
        .id("mission-control-fleet-detail")
        .a11y_desc(
            Role::Group,
            "panel.mission-control.fleet.detail",
            record.display_title(),
            instance_description(record),
        )
        .w_full()
        .px(px(PAD_X_PX))
        .py(px(10.0))
        .gap(px(2.0))
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .truncate()
                .child(record.display_title()),
        );
    for (label, value) in rows {
        card = card.child(
            h_flex()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(64.0))
                        .flex_shrink_0()
                        .text_color(muted)
                        .child(label),
                )
                .child(div().min_w_0().truncate().text_color(fg).child(value)),
        );
    }
    card.into_any_element()
}

/// A task agent Work shows inline in place of the `tasks-addon` page.
///
/// The panel writes it `Resolving` when the page opens an agent and clears it on every close;
/// `ConnApp` writes every later phase through [`super::RightPanel::set_task_agent_presentation`],
/// keyed on `(task_id, thread_id)`, so a reply for a closed or replaced request changes nothing.
#[derive(Clone)]
pub(crate) struct TaskAgentPresentation {
    /// The task the page opened the agent from, when it named one.
    pub(crate) task_id: Option<i64>,
    /// The agent's thread as the page asked for it: half of the lookup key, never a route.
    pub(crate) thread_id: String,
    /// The agent's label.
    pub(crate) title: String,
    /// The agent's role or model, or empty.
    pub(crate) detail: String,
    pub(crate) phase: TaskAgentPresentationPhase,
}

/// What Work shows of a task agent.
#[derive(Clone)]
pub(crate) enum TaskAgentPresentationPhase {
    /// Hub is being asked: a loading indicator, no conversation, no Station contact.
    Resolving,
    /// A live agent the user only watches, in its own read-only chat.
    ReadOnly(Entity<ChatView>),
    /// Hub keeps only history for the link: why, and that the task's detail page has it.
    History(String),
    /// Refused or unreachable: the error alone, with no conversation and no composer.
    Refused(String),
}

impl TaskAgentPresentation {
    /// Whether this is the request `(task_id, thread_id)` names.
    pub(crate) fn is_request(&self, task_id: Option<i64>, thread_id: &str) -> bool {
        self.task_id == task_id && self.thread_id == thread_id
    }

    /// Whether Work draws the agent's conversation: only a read-only live agent.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn shows_conversation(&self) -> bool {
        matches!(self.phase, TaskAgentPresentationPhase::ReadOnly(_))
    }

    /// The refusal Work shows in place of the conversation.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn refusal(&self) -> Option<&str> {
        match &self.phase {
            TaskAgentPresentationPhase::Refused(message) => Some(message),
            _ => None,
        }
    }

    /// Hub's history notice Work shows in place of the conversation.
    #[cfg(test)]
    pub(crate) fn history(&self) -> Option<&str> {
        match &self.phase {
            TaskAgentPresentationPhase::History(notice) => Some(notice),
            _ => None,
        }
    }
}

impl std::fmt::Debug for TaskAgentPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = match &self.phase {
            TaskAgentPresentationPhase::Resolving => "Resolving".to_owned(),
            TaskAgentPresentationPhase::ReadOnly(_) => "ReadOnly".to_owned(),
            TaskAgentPresentationPhase::History(notice) => format!("History({notice:?})"),
            TaskAgentPresentationPhase::Refused(message) => format!("Refused({message:?})"),
        };
        f.debug_struct("TaskAgentPresentation")
            .field("task_id", &self.task_id)
            .field("thread_id", &self.thread_id)
            .field("title", &self.title)
            .field("phase", &phase)
            .finish_non_exhaustive()
    }
}

/// Where a task agent's Back strip goes.
pub(super) struct TaskAgentCrumbs {
    /// `Tasks`: back to the board, closing the selected task.
    pub(super) on_board: Rc<dyn Fn(&mut Window, &mut App)>,
    /// `#id`: back to the task's detail page, which stays open.
    pub(super) on_task: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// A notice centred in the agent's body: Hub's history or a refusal.
fn task_agent_notice(
    id: &'static str,
    role: Role,
    ax_id: &'static str,
    icon: &'static str,
    color: Hsla,
    text: &str,
) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .px(px(PAD_X_PX))
        .child(
            h_flex()
                .id(id)
                .a11y(role, ax_id, text.to_owned())
                .test_support()
                .max_w(px(420.0))
                .gap(px(8.0))
                .items_center()
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(color)
                .child(superhero_icon(icon, 16.0, color))
                .child(div().min_w_0().child(text.to_owned())),
        )
        .into_any_element()
}

/// Work's inline task agent: the `Tasks / #id / agent` Back strip over its phase.
pub(super) fn render_task_agent(
    tokens: &Tokens,
    agent: &TaskAgentPresentation,
    crumbs: TaskAgentCrumbs,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let divider = to_hsla(tokens.shell_divider);
    let hover = to_hsla(tokens.shell_highlight);
    let TaskAgentCrumbs { on_board, on_task } = crumbs;

    let mut strip = h_flex()
        .id("tasks-agent-nav")
        .a11y_group("panel.tasks.agent.breadcrumbs", "Agent breadcrumbs")
        .test_support()
        .w_full()
        .h(px(BAR_HEIGHT_PX))
        .flex_shrink_0()
        .items_center()
        .gap(px(8.0))
        .px(px(8.0))
        .border_b_1()
        .border_color(divider)
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .child(
            h_flex()
                .id("tasks-agent-back")
                .a11y_button("panel.tasks.agent.back", "Tasks")
                .test_support()
                .flex_shrink_0()
                .items_center()
                .gap(px(4.0))
                .h(px(28.0))
                .pl(px(6.0))
                .pr(px(10.0))
                .rounded_full()
                .border_1()
                .border_color(divider)
                .bg(to_hsla(tokens.shell_control))
                .tab_index(0)
                .cursor_pointer()
                .text_color(fg)
                .hover(move |s| s.bg(hover))
                .on_click(move |_, window, cx| on_board(window, cx))
                .child(superhero_icon("superhero/chevron-left.svg", 16.0, muted))
                .child("Tasks"),
        );
    if let Some(task_id) = agent.task_id {
        strip = strip
            .child(div().text_color(muted.opacity(0.60)).child("/"))
            .child(
                div()
                    .id("tasks-agent-crumb-task")
                    .a11y_button("panel.tasks.agent.crumb-task", format!("#{task_id}"))
                    .test_support()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .text_color(muted)
                    .hover(move |s| s.text_color(fg))
                    .on_click(move |_, window, cx| on_task(window, cx))
                    .child(format!("#{task_id}")),
            );
    }
    strip = strip
        .child(div().text_color(muted.opacity(0.60)).child("/"))
        .child(
            h_flex()
                .id("tasks-agent-title")
                .a11y_group("panel.tasks.agent.title", agent.title.clone())
                .min_w_0()
                .gap(px(6.0))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(fg)
                        .child(agent.title.clone()),
                )
                .when(!agent.detail.is_empty(), |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .text_color(muted)
                            .child(agent.detail.clone()),
                    )
                }),
        );

    let body = match &agent.phase {
        TaskAgentPresentationPhase::Resolving => div()
            .id("tasks-agent-resolving")
            .a11y(Role::Status, "panel.tasks.agent.resolving", "Opening agent")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(superhero_icon("superhero/spinner.svg", 18.0, muted))
            .into_any_element(),
        TaskAgentPresentationPhase::ReadOnly(chat) => div()
            .id("tasks-agent-conversation")
            .a11y_group("panel.tasks.agent.conversation", "Agent conversation")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(chat.clone())
            .into_any_element(),
        TaskAgentPresentationPhase::History(notice) => task_agent_notice(
            "tasks-agent-history",
            Role::Status,
            "panel.tasks.agent.history",
            "superhero/clock.svg",
            muted,
            notice,
        ),
        TaskAgentPresentationPhase::Refused(message) => task_agent_notice(
            "tasks-agent-error",
            Role::Alert,
            "panel.tasks.agent.error",
            "superhero/error-circle.svg",
            to_hsla(tokens.destructive),
            message,
        ),
    };

    v_flex()
        .id("tasks-agent-page")
        .a11y_group("panel.tasks.agent", format!("Agent {}", agent.title))
        .size_full()
        .min_h_0()
        .child(strip)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_desktop::orbit::{OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};

    fn record(
        id: i64,
        node: Option<&str>,
        availability: OrbitInstanceAvailability,
    ) -> OrbitFleetInstance {
        OrbitFleetInstance {
            instance_id: id,
            name: format!("task-{id}"),
            project_id: Some(7),
            project_name: Some("Orbit".to_owned()),
            project_slug: Some("orbit".to_owned()),
            node_name: node.map(str::to_owned),
            status: if availability == OrbitInstanceAvailability::Unavailable {
                "failed".to_owned()
            } else {
                "active".to_owned()
            },
            power_state: None,
            environment_id: (availability != OrbitInstanceAvailability::NoStation)
                .then(|| format!("env-{id}")),
            availability,
        }
    }

    #[test]
    fn mission_control_fleet_groups_every_record_by_node() {
        let mut fleet = OrbitFleet {
            instance_environment_ids: Some(Default::default()),
            inventory: vec![
                record(3, Some("mini"), OrbitInstanceAvailability::NoStation),
                record(1, Some("Beast"), OrbitInstanceAvailability::Sleeping),
                record(2, None, OrbitInstanceAvailability::Unavailable),
            ],
            ..OrbitFleet::default()
        };
        fleet.registry_nodes = serde_json::from_value(serde_json::json!([
            {"name": "beast", "host": "10.0.0.1", "wireguard_ip": null, "online": true},
            {"name": "vpn", "host": "10.0.0.2", "wireguard_ip": null, "online": false}
        ]))
        .expect("registry nodes");
        fleet.nodes.push(OrbitServerTarget {
            server_id: "env-beast".to_owned(),
            label: "beast".to_owned(),
            url: "http://10.0.0.1:3773/".to_owned(),
            server_version: None,
            registered_by: Some("beast".to_owned()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Node {
                node_name: "beast".to_owned(),
                roles: Vec::new(),
                is_primary_agent: false,
            },
        });
        let view = MissionControlFleet::from_fleet(&fleet);
        assert!(view.loaded);
        let shape: Vec<_> = view
            .groups
            .iter()
            .map(|group| {
                (
                    group
                        .node
                        .as_ref()
                        .map(|n| (n.name.clone(), n.online, n.station)),
                    group
                        .instances
                        .iter()
                        .map(|r| r.instance_id)
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                (Some(("beast".to_owned(), Some(true), true)), vec![1]),
                (Some(("mini".to_owned(), None, false)), vec![3]),
                (Some(("vpn".to_owned(), Some(false), false)), vec![]),
                (None, vec![2]),
            ]
        );
        assert_eq!(
            view.instance(1).map(instance_description).as_deref(),
            Some("sleeping · on Beast · Hub #1")
        );
        assert_eq!(view.instances().count(), 3);
        assert!(!MissionControlFleet::from_fleet(&OrbitFleet::default()).loaded);
    }
}
