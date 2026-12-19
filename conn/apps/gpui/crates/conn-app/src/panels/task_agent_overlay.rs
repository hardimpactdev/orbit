//! Native read-only task agent conversation overlay rendered inside [`super::RightPanel`] over
//! the bundled `tasks-addon` web panel when the user clicks an agent row on a task detail page.
//!
//! Displays `Tasks / #id / agent` breadcrumbs, the task's title and agent role/model, and the
//! remote agent's read-only [`crate::chat::ChatView`] without disturbing the main chat or sidebar.

use std::rc::Rc;

use conn_theme::Tokens;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, App, Entity, FontWeight, TestSupportExt as _, Window, div, px};

use crate::a11y::ConnA11yExt as _;
use crate::chat::ChatView;
use crate::panels::chrome::{UI_LINE_HEIGHT_PX, UI_TEXT_PX};
use crate::panels::color::to_hsla;
use crate::panels::header::superhero_icon;

const PAD_X_PX: f32 = 18.0;
const NAV_HEIGHT_PX: f32 = 49.0;

/// Active read-only task-agent conversation shown in place of the `tasks-addon` CEF view.
#[derive(Clone)]
pub(super) struct TaskAgentOverlayState {
    pub(super) task_id: Option<i64>,
    pub(super) title: String,
    pub(super) detail: String,
    pub(super) chat: Option<Entity<ChatView>>,
    /// The terminal error the page shows in place of the conversation (the Gateway refused the
    /// agent's machine). No row of the thread draws while it is set.
    pub(super) error: Option<String>,
    /// Hub's answer that the conversation is no longer live: the page shows where its kept
    /// history is instead, and draws no row of the thread.
    pub(super) history: Option<TaskAgentHistoryNotice>,
}

/// What the agent page says in place of a conversation that is no longer live, from Hub's
/// `AgentLinkDisposition::History`. The page never wakes the machine or asks its Station.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskAgentHistoryNotice {
    pub(crate) task_id: i64,
    /// Why the conversation is not live (asleep, gone, ended…), in the user's words.
    pub(crate) reason: String,
    /// What Hub kept of it (`complete`, `incomplete`, `unavailable`, `archived`), in words.
    pub(crate) availability: String,
    pub(crate) state: conn_desktop::orbit::AgentHistoryState,
}

impl TaskAgentOverlayState {
    /// Whether the page draws its read-only conversation: it has one and no terminal error.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn shows_conversation(&self) -> bool {
        self.chat.is_some() && self.error.is_none() && self.history.is_none()
    }
}

impl std::fmt::Debug for TaskAgentOverlayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskAgentOverlayState")
            .field("task_id", &self.task_id)
            .field("title", &self.title)
            .field("has_chat", &self.chat.is_some())
            .field("error", &self.error)
            .field("history", &self.history)
            .finish()
    }
}

/// Where the overlay's breadcrumbs navigate.
pub(super) struct TaskAgentOverlayCallbacks {
    /// `Tasks`: close the overlay and return to the board.
    pub(super) on_board: Rc<dyn Fn(&mut Window, &mut App)>,
    /// `#id`: close the overlay and return to the task's detail view.
    pub(super) on_task: Rc<dyn Fn(&mut Window, &mut App)>,
}

pub(super) fn render_task_agent_overlay(
    tokens: &Tokens,
    state: &TaskAgentOverlayState,
    callbacks: TaskAgentOverlayCallbacks,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let divider = to_hsla(tokens.shell_divider);
    let hover = to_hsla(tokens.shell_highlight);

    let on_board = Rc::clone(&callbacks.on_board);
    let on_task = Rc::clone(&callbacks.on_task);
    let mut nav = h_flex()
        .id("tasks-agent-nav")
        .a11y_group("panel.tasks.agent.breadcrumbs", "Agent breadcrumbs")
        .w_full()
        .h(px(NAV_HEIGHT_PX))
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
                .flex_shrink_0()
                .items_center()
                .gap(px(4.0))
                .h(px(32.0))
                .pl(px(8.0))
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

    if let Some(task_id) = state.task_id {
        nav = nav
            .child(div().text_color(muted.opacity(0.60)).child("/"))
            .child(
                div()
                    .id("tasks-agent-crumb-task")
                    .a11y_button("panel.tasks.agent.crumb-task", state.title.clone())
                    .flex_shrink_0()
                    .cursor_pointer()
                    .text_color(muted)
                    .hover(move |s| s.text_color(fg))
                    .on_click(move |_, window, cx| on_task(window, cx))
                    .child(format!("#{task_id}")),
            );
    }

    nav = nav
        .child(div().text_color(muted.opacity(0.60)).child("/"))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(fg.opacity(0.85))
                .child(if state.detail.is_empty() {
                    state.title.clone()
                } else {
                    state.detail.clone()
                }),
        );

    let title_block = v_flex()
        .id("tasks-agent-title")
        .a11y_group("panel.tasks.agent.title", state.title.clone())
        .w_full()
        .flex_shrink_0()
        .px(px(PAD_X_PX))
        .py(px(14.0))
        .gap(px(2.0))
        .border_b_1()
        .border_color(divider)
        .child(
            div()
                .text_size(px(18.0))
                .line_height(px(24.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(state.title.clone()),
        )
        .when(!state.detail.is_empty(), |el| {
            el.child(
                div()
                    .truncate()
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(state.detail.clone()),
            )
        });

    let history = state.history.clone().filter(|_| state.error.is_none());
    let body = match (state.error.clone(), state.chat.clone()) {
        (None, _) if let Some(history) = history => {
            let on_history = Rc::clone(&callbacks.on_task);
            let text = format!("{} {}", history.reason, history.availability);
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .px(px(PAD_X_PX))
                .child(
                    v_flex()
                        .id("tasks-agent-history")
                        .a11y_group("panel.tasks.agent.history", text.clone())
                        .test_support()
                        .max_w(px(420.0))
                        .gap(px(12.0))
                        .items_center()
                        .text_size(px(UI_TEXT_PX))
                        .line_height(px(UI_LINE_HEIGHT_PX))
                        .text_color(muted)
                        .child(
                            h_flex()
                                .gap(px(8.0))
                                .items_center()
                                .child(superhero_icon("superhero/history.svg", 16.0, muted))
                                .child(div().min_w_0().child(text)),
                        )
                        .child(
                            h_flex()
                                .id("tasks-agent-history-open")
                                .a11y_button("panel.tasks.agent.history.open", "Open task history")
                                .test_support()
                                .h(px(28.0))
                                .px(px(10.0))
                                .items_center()
                                .rounded_full()
                                .border_1()
                                .border_color(divider)
                                .bg(to_hsla(tokens.shell_control))
                                .tab_index(0)
                                .cursor_pointer()
                                .text_color(fg)
                                .hover(move |s| s.bg(hover))
                                .on_click(move |_, window, cx| on_history(window, cx))
                                .child(format!("Open task #{} history", history.task_id)),
                        ),
                )
                .into_any_element()
        }
        // A refusal is final: the page says why and draws nothing of the thread.
        (Some(error), _) => {
            let destructive = to_hsla(tokens.destructive);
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
                        .id("tasks-agent-error")
                        .a11y(
                            gpui_kit::Role::Alert,
                            "panel.tasks.agent.error",
                            error.clone(),
                        )
                        .test_support()
                        .max_w(px(420.0))
                        .gap(px(8.0))
                        .items_center()
                        .text_size(px(UI_TEXT_PX))
                        .line_height(px(UI_LINE_HEIGHT_PX))
                        .text_color(destructive)
                        .child(superhero_icon(
                            "superhero/error-circle.svg",
                            16.0,
                            destructive,
                        ))
                        .child(div().min_w_0().child(error)),
                )
                .into_any_element()
        }
        (None, Some(chat)) => div()
            .id("tasks-agent-conversation")
            .a11y_group("panel.tasks.agent.conversation", "Agent conversation")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(chat)
            .into_any_element(),
        (None, None) => div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(superhero_icon("superhero/spinner.svg", 18.0, muted))
            .into_any_element(),
    };

    v_flex()
        .id("tasks-agent-page")
        .a11y_group("panel.tasks.agent", format!("Agent {}", state.title))
        .size_full()
        .min_h_0()
        .child(nav)
        .child(title_block)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{Context, Render, TestAppContext};

    use super::*;

    struct Page {
        tokens: Tokens,
        state: TaskAgentOverlayState,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            render_task_agent_overlay(
                &self.tokens,
                &self.state,
                TaskAgentOverlayCallbacks {
                    on_board: Rc::new(|_, _| {}),
                    on_task: Rc::new(|_, _| {}),
                },
            )
        }
    }

    /// Draws the overlay for `error` over a live read-only chat and returns whether the error
    /// alert and the conversation are on screen.
    fn draw(cx: &mut TestAppContext, error: Option<&str>) -> (bool, bool) {
        let error = error.map(str::to_owned);
        cx.update(gpui_kit::init);
        let Some(theme) = conn_theme::theme_by_id("dark-ocean") else {
            panic!("dark-ocean is built in");
        };
        let tokens = Tokens::derive(&theme);
        cx.update(|cx| crate::theme::apply_kit_theme(&tokens, cx));
        let label = error.clone();
        let window = cx.add_window(move |window, cx| {
            let chat = cx.new(|cx| {
                let mut chat = ChatView::new(tokens.clone(), None, window, cx);
                chat.set_read_only(true, cx);
                chat
            });
            Page {
                tokens,
                state: TaskAgentOverlayState {
                    task_id: Some(425),
                    title: "Fix task-agent routing".to_owned(),
                    detail: "coder".to_owned(),
                    chat: Some(chat),
                    error,
                    history: None,
                },
            }
        });
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            let alert = label
                .as_deref()
                .is_some_and(|label| window.try_find_by_label(label).is_some());
            (
                alert,
                window.try_find_by_label("Agent conversation").is_some(),
            )
        })
        .unwrap_or_else(|e| panic!("window: {e}"))
    }

    /// A refused session ends the page with a visible error and draws no conversation (and so
    /// no row and no composer) under it.
    #[gpui_kit::test]
    fn task_agent_empty_cache_denial_shows_error_in_the_overlay(cx: &mut TestAppContext) {
        let error = "You don’t have access to this agent’s machine (node_access.required).";
        assert_eq!(draw(cx, Some(error)), (true, false));
    }

    /// Without an error the page draws its read-only conversation.
    #[gpui_kit::test]
    fn task_agent_overlay_draws_its_conversation_without_an_error(cx: &mut TestAppContext) {
        assert_eq!(draw(cx, None), (false, true));
    }
}
