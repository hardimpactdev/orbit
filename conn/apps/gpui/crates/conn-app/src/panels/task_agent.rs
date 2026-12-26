//! A task agent shown inline in place of the add-on page that opened it (`openTaskAgent`):
//! a Back strip (`Tasks / #id / agent`) over Conn's read-only [`ChatView`], Hub's history
//! notice or the refusal that ended it. The page stays mounted and hidden underneath, so its
//! route is still there on the way back.

use std::rc::Rc;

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

/// A task agent shown inline in place of the add-on page that opened it.
///
/// The panel writes it `Resolving` when the page opens an agent and clears it on every close;
/// `ConnMacApp` writes every later phase through [`super::RightPanel::set_task_agent_presentation`],
/// keyed on `(task_id, thread_id)`, so a reply for a closed or replaced request changes nothing.
#[derive(Clone)]
pub(crate) struct TaskAgentPresentation {
    /// The thread whose panel opened the agent. Only that thread's page is covered: another
    /// thread's tab for the same add-on never shows it.
    pub(crate) owner: Option<conn_state::PanelOwner>,
    /// The add-on whose page opened the agent and which the agent covers.
    pub(crate) addon_id: String,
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

/// What the panel shows of a task agent.
#[derive(Clone)]
pub(crate) enum TaskAgentPresentationPhase {
    /// Hub is being asked: a loading indicator, no conversation, no Conn Server contact.
    Resolving,
    /// A live agent the user only watches, in its own read-only chat.
    ReadOnly(Entity<ChatView>),
    /// Hub keeps only history for the link: why, and that the task's detail page has it.
    History(String),
    /// Refused or unreachable: the error alone, with no conversation and no composer.
    Refused(String),
}

impl TaskAgentPresentation {
    /// Whether the agent covers `owner`'s page of add-on `addon_id`.
    pub(crate) fn covers(&self, owner: Option<&conn_state::PanelOwner>, addon_id: &str) -> bool {
        self.addon_id == addon_id && self.owner.as_ref() == owner
    }

    /// Whether this is the request `(task_id, thread_id)` names.
    pub(crate) fn is_request(&self, task_id: Option<i64>, thread_id: &str) -> bool {
        self.task_id == task_id && self.thread_id == thread_id
    }

    /// Whether the panel draws the agent's conversation: only a read-only live agent.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn shows_conversation(&self) -> bool {
        matches!(self.phase, TaskAgentPresentationPhase::ReadOnly(_))
    }

    /// The refusal the panel shows in place of the conversation.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn refusal(&self) -> Option<&str> {
        match &self.phase {
            TaskAgentPresentationPhase::Refused(message) => Some(message),
            _ => None,
        }
    }

    /// Hub's history notice the panel shows in place of the conversation.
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
            .field("owner", &self.owner)
            .field("addon_id", &self.addon_id)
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

/// The inline task agent: the `Tasks / #id / agent` Back strip over its phase.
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
