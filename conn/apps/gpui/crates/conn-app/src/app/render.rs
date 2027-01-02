//! The `Render` impl and the regions it assembles: the sidebar, the header, the chat column, the
//! right panel and the gaps between them.

use conn_state::RightPanelTab;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, Styled as _,
    TestSupportExt as _, Window, div, px,
};

use crate::a11y::ConnA11yExt as _;
use crate::chat::ChatWidth;
use crate::header::details_card::{
    DETAILS_CARD_BOTTOM_SPACE_PX, DETAILS_CARD_INSET_PX, DETAILS_CARD_SIDE_SPACE_PX,
    DETAILS_CARD_WIDTH_PX, DetailsCardProps, render_thread_details_card,
};
use crate::header::{ChatHeaderProps, render_chat_header};
use crate::shell::{
    Beside, GAP_GRAB_PX, OverlayEdge, PANEL_GAP_PX, card_content_corners, inset_card, is_narrow,
    narrow_overlay, narrow_panel_bounds, narrow_sidebar_bounds, outer_shell_fill, panel_gap,
};
use crate::sidebar::drafts::{DraftRowView, DraftSidebar, UndoNotice};
use crate::sidebar::thread_list::{SidebarMarks, ThreadHoverView, render_thread_sidebar};
use crate::sidebar::thread_menu::render_thread_action_menu;
use crate::theme::hsla;
use gpui_kit::prelude::FluentBuilder as _;

use super::{
    ConnMacApp, FocusBrowserAddress, NewRightPanelSurface, NewThread, RENDERS, SeamDrag,
    ToggleRightPanel, ToggleSidebar, ToggleTerminal, regions,
};

/// How far one arrow key press moves a focused gap.
const GAP_KEY_STEP_PX: f32 = 8.0;
/// The line in a gap that has the keyboard focus.
const GAP_FOCUS_LINE_PX: f32 = 2.0;

/// Notes every pointer press, release, move and scroll in the window it is in, for the idle
/// auto-reload clock. Keys are noted where the app gets them, for every window at once
/// (`ConnMacApp::new`).
pub(crate) fn input_activity_probe() -> impl gpui_kit::IntoElement {
    gpui_kit::canvas(
        |_, _, _| {},
        |_, (), window, _| {
            window.on_mouse_event(|_: &gpui_kit::MouseDownEvent, phase, _, _| {
                if phase == gpui_kit::DispatchPhase::Capture {
                    conn_ui::activity::note_user_input();
                }
            });
            window.on_mouse_event(|_: &gpui_kit::MouseUpEvent, phase, _, _| {
                if phase == gpui_kit::DispatchPhase::Capture {
                    conn_ui::activity::note_user_input();
                }
            });
            window.on_mouse_event(|_: &gpui_kit::MouseMoveEvent, phase, _, _| {
                if phase == gpui_kit::DispatchPhase::Capture {
                    conn_ui::activity::note_user_input();
                }
            });
            window.on_mouse_event(|_: &gpui_kit::ScrollEvent, phase, _, _| {
                if phase == gpui_kit::DispatchPhase::Capture {
                    conn_ui::activity::note_user_input();
                }
            });
        },
    )
    .absolute()
    .size_full()
}

impl ConnMacApp {
    /// The resize handle over the gap beside the sidebar or the right panel: it takes the gap and
    /// [`GAP_GRAB_PX`] of the card on either side, below the header. Only the pointer's shape
    /// says so; keyboard focus shows a line in the middle of the gap. Dragging resizes, a
    /// double-click resets the width, and the left and right arrow keys move the gap.
    ///
    /// The root draws it over the cards, so what a card shows under it (a web page) does not take
    /// the press.
    fn render_gap_handle(
        &self,
        right_panel: bool,
        viewport: (f32, f32),
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement + use<> {
        use gpui_kit::{CursorStyle, KeyDownEvent, MouseButton, MouseDownEvent};
        let line = hsla(self.tokens.muted_foreground);
        // Both as drawn, which may be narrower than the widths kept for them: the drag starts from
        // what the user sees.
        let sidebar_width_now = self.sidebar_effective_width(viewport.0);
        let panel_width_now = self.right_panel_effective_width(viewport.0);
        let focus = &self.seam_focus[usize::from(right_panel)];
        let focused = focus.is_focused(window) && window.last_input_was_keyboard();
        let gap_left = if right_panel {
            self.chat_column_left(viewport.0) + self.chat_column_width(viewport.0)
        } else {
            sidebar_width_now
        };
        div()
            .id(if right_panel {
                "seam-right-panel"
            } else {
                "seam-sidebar"
            })
            .test_support()
            .a11y_button(
                if right_panel {
                    "shell.seam.right-panel"
                } else {
                    "shell.seam.sidebar"
                },
                if right_panel {
                    "Resize panel"
                } else {
                    "Resize sidebar"
                },
            )
            .track_focus(focus)
            .absolute()
            .top(px(self.geometry.header_height_px))
            .bottom(px(self.geometry.shell_inset_px))
            .left(px(gap_left - GAP_GRAB_PX))
            .w(px(PANEL_GAP_PX + 2.0 * GAP_GRAB_PX))
            .flex()
            .justify_center()
            .block_mouse_except_scroll()
            .cursor(CursorStyle::ResizeLeftRight)
            .when(focused, |handle| {
                handle.child(div().w(px(GAP_FOCUS_LINE_PX)).h_full().bg(line))
            })
            .on_key_down(cx.listener(move |app, event: &KeyDownEvent, _, cx| {
                let by = match event.keystroke.key.as_str() {
                    "left" => -GAP_KEY_STEP_PX,
                    "right" => GAP_KEY_STEP_PX,
                    _ => return,
                };
                cx.stop_propagation();
                app.move_seam_by(right_panel, by, viewport, cx);
                app.save_thread_panels(cx);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |app, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    // A drag leaves the keyboard where it is, in the composer or a web page.
                    window.prevent_default();
                    let x = f32::from(event.position.x);
                    if event.click_count >= 2 {
                        // `resetSidebarWidth`: back to the default, which is then not kept.
                        let (kept_sidebar, kept_panel) = app.sidebar.saved_widths();
                        if right_panel {
                            app.layout
                                .set_right_panel_width(conn_state::RIGHT_PANEL_DEFAULT_WIDTH);
                            app.sidebar.remember_widths(kept_sidebar, None);
                        } else {
                            app.layout
                                .set_sidebar_width(conn_state::SIDEBAR_DEFAULT_WIDTH);
                            app.sidebar.remember_widths(None, kept_panel);
                        }
                        app.seam_drag = None;
                    } else if right_panel {
                        app.seam_drag = Some(SeamDrag::RightPanel {
                            from_x: x,
                            start: panel_width_now,
                            initial: app.layout.right_panel_width,
                        });
                    } else {
                        app.seam_drag = Some(SeamDrag::Sidebar {
                            from_x: x,
                            start: sidebar_width_now,
                            initial: app.layout.sidebar_width,
                        });
                    }
                    cx.notify();
                }),
            )
    }

    /// The thread header: the [`regions::ShellRegion`] that draws it renders through here.
    pub(crate) fn render_header_region(
        &self,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let chat_width =
            ChatWidth::of(self.chat_column_width(f32::from(window.viewport_size().width)));
        render_chat_header(
            &ChatHeaderProps {
                timeline: self
                    .layout
                    .selected_thread_id
                    .as_deref()
                    .and_then(|id| self.thread(id)),
                shell: &self.shell,
                layout: &self.layout,
                draft_project_id: self.draft.as_ref().map(|d| d.project_id.as_str()),
                details_open: self.thread_details.open,
                terminal_open: self.terminal_drawer_open,
                header_rename: (self.rename_in_header && self.renaming_thread_id.is_some())
                    .then_some(&self.rename_input),
                chat_width,
                tokens: &self.tokens,
                geometry: &self.geometry,
            },
            cx,
        )
        .into_any_element()
    }

    pub(super) fn render_chat_column(
        &self,
        (viewport_w, viewport_h): (f32, f32),
        drawer_height: f32,
        scale_factor: f32,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let header = regions::header_region(&self.regions.header, self.geometry.header_height_px);

        let beside = self.beside_chat(viewport_w);

        // Conn hosts the terminal as a bottom sheet in the chat card (`ThreadTerminalDrawer`).
        let chat = if self.terminal_drawer_visible() {
            let terminal = self.right_panel.read(cx).terminal_entity();
            // A thread shown again with its drawer open starts the shell here, as the tab does.
            terminal.update(cx, |terminal, cx| terminal.ensure_started(cx));
            div()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(self.chat.clone()),
                )
                .child(super::terminal_drawer::render_terminal_drawer(
                    &terminal,
                    drawer_height,
                    &self.tokens,
                    cx,
                ))
        } else {
            div().child(self.chat.clone())
        };
        let chat_card = inset_card(&self.tokens, &self.geometry, beside, chat);

        let mut column = div()
            .id("conn-chat-column")
            .test_support()
            .a11y(gpui_kit::Role::Main, "shell.chat-column", "Conversation")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(header)
            .child(chat_card);

        // The thread details, in the top right corner of the thread's card.
        if self.thread_details.open
            && self.draft.is_none()
            && let Some(thread) = self.selected_thread_record()
        {
            let environment_label = self
                .hover_environment_label(self.layout.selected_thread_id.as_deref())
                .unwrap_or_else(|| "Local".to_owned());
            let subagent_children = self
                .selected_timeline()
                .map(|timeline| {
                    self.subagent_children(timeline, self.layout.selected_thread_id.as_deref())
                })
                .unwrap_or_default();
            // The thread's card has no right margin when the gap to the right panel follows it.
            let card_right_margin = if beside.right {
                0.0
            } else {
                self.geometry.shell_inset_px
            };
            let card_width = DETAILS_CARD_WIDTH_PX
                .min((self.chat_column_width(viewport_w) - DETAILS_CARD_SIDE_SPACE_PX).max(0.0));
            let card_top = self.geometry.header_height_px + DETAILS_CARD_INSET_PX;
            let card = render_thread_details_card(
                &DetailsCardProps {
                    shell: &self.shell,
                    thread,
                    state: &self.thread_details,
                    task_links: self.selected_timeline().map(|t| &t.task_links),
                    can_load_task_links: self.can_load_task_links(),
                    timeline: self.selected_timeline(),
                    catalog: self.server_config.catalog(),
                    subagent_children: &subagent_children,
                    agents: &self.sidebar_agents(),
                    turning: &self.regions.details_badges,
                    scale_factor,
                    environment_label: &environment_label,
                    width: card_width,
                    max_height: (viewport_h
                        - card_top
                        - self.geometry.shell_inset_px
                        - DETAILS_CARD_BOTTOM_SPACE_PX)
                        .max(0.0),
                    tokens: &self.tokens,
                },
                cx,
            );
            column = column.child(conn_ui::overlay::scoped(
                &self.regions.details_cover,
                || {
                    conn_ui::overlay::deferred(
                        div()
                            .absolute()
                            .top(px(card_top))
                            .right(px(card_right_margin + DETAILS_CARD_INSET_PX))
                            .child(card),
                    )
                    .with_priority(4)
                },
            ));
        }
        column
    }

    /// A `1`-`9` key with no control focused picks the pending question's option, as a key
    /// pressed on a page's body does in Conn. The chat must be showing.
    pub(super) fn pick_question_option_from_idle_focus(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let chat_hidden = self.layout.right_panel_open && self.right_panel_maximized;
        // A sidebar row focused by the pointer is as idle as the page body; one focused by keys
        // keeps its keys (`[data-sidebar-row]:focus-visible`).
        let idle = window.focused(cx).is_none_or(|focused| {
            focused == self.focus_handle
                || (!window.last_input_was_keyboard() && self.sidebar_tree.owns(&focused))
        });
        if chat_hidden || !idle {
            return false;
        }
        self.chat
            .update(cx, |chat, cx| chat.on_question_key(event, window, cx, true))
    }

    /// The web panel whose route controls the header shows on `surface`: the add-on of an
    /// add-on tab, or the one a native surface shows (Tasks, Pull request, the Pull requests
    /// inbox), when it loads from an address. A packaged panel loads its files and has none.
    pub(crate) fn route_addon_for_surface(
        &self,
        surface: &conn_state::PanelSurface,
    ) -> Option<(&crate::panels::addons::PanelAddon, String)> {
        let conn_state::PanelSurface::Kind(tab) = surface else {
            return None;
        };
        let id = crate::panels::surface_addon_id(tab)?;
        let addon = self
            .panel_addons
            .iter()
            .find(|addon| addon.manifest.id == id && addon.placeholder.is_none())?;
        addon.external_url().map(|active_url| (addon, active_url))
    }

    pub(super) fn render_right_panel_column(
        &self,
        viewport_w: f32,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        use crate::panels::header::{
            PanelHeaderCallbacks, PanelHeaderProps, PanelRouteSwitcher, render_panel_header_with,
        };
        use std::rc::Rc;
        let app = cx.entity();
        let available_tabs = self.available_right_panel_tabs();
        let open_tabs = self.visible_right_panel_tabs();
        let active_surface =
            self.right_panel
                .read(cx)
                .displayed_surface(self.right_panel_surface(), &open_tabs, cx);
        let browser_titles = self.browser_tab_titles(cx);
        let terminal_machine = self.right_panel.read(cx).terminal_machine(cx);
        let tab_bar = self.right_panel.read(cx).tab_bar.clone();
        let active_route_addon = self.route_addon_for_surface(&active_surface);
        let active_route_default = active_route_addon
            .as_ref()
            .and_then(|(addon, _)| addon.default_url());
        let route_switcher = active_route_addon.as_ref().map(|(addon, active_url)| {
            let panel_id = addon.manifest.id.clone();
            let orbit_project = addon.orbit_project();
            let instances = orbit_project
                .and_then(|slug| self.orbit_project_instances.get(slug))
                .map_or(&[][..], Vec::as_slice);
            let is_preview = addon.preview_url().is_some();
            PanelRouteSwitcher {
                panel_id: &addon.manifest.id,
                active_url: active_url.as_str(),
                default_url: active_route_default.as_deref(),
                is_preview,
                orbit_project,
                instances,
                menu_open: self.panel_route_menu_open,
                on_toggle_menu: {
                    let app = app.clone();
                    let orbit_slug = orbit_project.map(str::to_owned);
                    Rc::new(move |_, cx| {
                        app.update(cx, |this, cx| {
                            this.right_panel_add_menu_open = false;
                            this.panel_route_menu_open = !this.panel_route_menu_open;
                            if this.panel_route_menu_open
                                && let Some(slug) = orbit_slug.as_deref()
                            {
                                this.refresh_orbit_project_instances(slug, cx);
                            }
                            cx.notify();
                        });
                    })
                },
                on_select_route: {
                    let app = app.clone();
                    let panel_id = panel_id.clone();
                    Rc::new(move |url, _, cx| {
                        app.update(cx, |this, cx| {
                            this.set_panel_route(&panel_id, url, cx).detach();
                        });
                    })
                },
                on_reload: {
                    let app = app.clone();
                    Rc::new(move |_, cx| {
                        app.update(cx, |this, cx| {
                            this.panel_route_menu_open = false;
                            this.right_panel
                                .update(cx, |panel, cx| panel.reload_addon(&panel_id, cx));
                            cx.notify();
                        });
                    })
                },
            }
        });
        let owns_window_leading_edge = self.right_panel_maximized && !self.layout.sidebar_open;
        let windows = self.header_windows(cx);
        let header = render_panel_header_with(
            PanelHeaderProps {
                open_tabs: &open_tabs,
                browser_titles: &browser_titles,
                active_tab: self.right_panel_tabs.id_of(&active_surface),
                tab_bar: &tab_bar,
                room: Some((self.right_panel_drawn_width(viewport_w), window)),
                maximized: self.right_panel_maximized,
                owns_window_leading_edge,
                panel_open: self.layout.right_panel_open,
                add_menu_open: self.right_panel_add_menu_open,
                add_menu_place: &self.right_panel_add_menu_place,
                available_tabs: &available_tabs,
                addons: &self.panel_addons,
                has_project: self.shown_thread_has_project(),
                terminal_machine: terminal_machine.as_deref(),
                route_switcher,
                tokens: &self.tokens,
            },
            PanelHeaderCallbacks {
                on_select_tab: {
                    let app = app.clone();
                    Rc::new(move |tab, _, cx| {
                        app.update(cx, |this, cx| {
                            this.panel_route_menu_open = false;
                            this.select_open_tab(&tab, cx);
                        });
                    })
                },
                on_close_tab: Some({
                    let app = app.clone();
                    Rc::new(move |tab, _, cx| {
                        app.update(cx, |this, cx| {
                            this.panel_route_menu_open = false;
                            this.close_open_tab(&tab, cx);
                        });
                    })
                }),
                on_move_tab: {
                    let app = app.clone();
                    Rc::new(move |tab, onto, _, cx| {
                        app.update(cx, |this, cx| this.move_right_panel_tab(&tab, &onto, cx));
                    })
                },
                on_toggle_add_menu: {
                    let app = app.clone();
                    Rc::new(move |window, cx| {
                        app.update(cx, |this, cx| {
                            this.panel_route_menu_open = false;
                            this.right_panel_add_menu_open = !this.right_panel_add_menu_open;
                            if this.right_panel_add_menu_open {
                                this.reload_panel_addons(cx);
                                // Conn focuses the trigger, so the menu's letter keys and
                                // Escape reach it whatever had the keyboard before.
                                window.focus(&this.focus_handle, cx);
                            }
                            cx.notify();
                        });
                    })
                },
                on_dismiss_add_menu: {
                    let app = app.clone();
                    Rc::new(move |_, cx| app.update(cx, |this, cx| this.dismiss_add_menu(cx)))
                },
                on_add_tab: {
                    let app = app.clone();
                    Rc::new(move |tab, _, cx| {
                        app.update(cx, |this, cx| this.add_right_panel_tab(tab, cx));
                    })
                },
                on_toggle_maximize: {
                    let app = app.clone();
                    Rc::new(move |_, cx| {
                        app.update(cx, |this, cx| this.toggle_right_panel_maximized(cx));
                    })
                },
                on_toggle_panel: {
                    let app = app.clone();
                    Rc::new(move |_, cx| {
                        app.update(cx, |this, cx| this.toggle_right_panel(cx));
                    })
                },
                on_open_sidebar: Rc::new(move |_, cx| {
                    app.update(cx, |this, cx| this.toggle_sidebar(cx));
                }),
                on_open_settings: {
                    let app = cx.entity();
                    Rc::new(move |window, cx| {
                        app.update(cx, |this, cx| {
                            this.dismiss_thread_hover(cx);
                            this.open_settings(window, cx);
                        });
                    })
                },
            },
            Some(windows),
        );

        let narrow = is_narrow(viewport_w);
        let corners = card_content_corners(&self.geometry);
        let clip = self.right_panel.read(cx).card_clip.clone();
        let content = div().on_children_prepainted(move |children, _, _| {
            if let [content] = children.as_slice() {
                clip.set(*content, corners);
            }
        });
        let content = if self.right_panel_shows_launcher() {
            content.child(crate::panels::header::render_panel_launcher(
                &self.tokens,
                &available_tabs,
                &self.panel_addons,
                self.shown_thread_has_project(),
                Rc::new({
                    let app = cx.entity();
                    move |tab, _, cx| {
                        app.update(cx, |this, cx| this.add_right_panel_tab(tab, cx));
                    }
                }),
            ))
        } else {
            content.child(self.right_panel.clone())
        };
        let card = inset_card(
            &self.tokens,
            &self.geometry,
            Beside {
                left: !owns_window_leading_edge && !narrow,
                right: false,
            },
            content,
        );

        let column = div()
            .id("conn-right-panel-column")
            .a11y(
                gpui_kit::Role::Complementary,
                "shell.right-panel-column",
                "Right panel",
            )
            .flex()
            .flex_col()
            .h_full();
        let column = if self.right_panel_maximized {
            column.flex_1().min_w_0()
        } else {
            column
                .w(px(self.right_panel_effective_width(viewport_w)))
                .flex_shrink_0()
        };
        column
            .child(header)
            .children(self.render_task_preview_bar(cx))
            .child(card)
    }
}

impl ConnMacApp {
    /// The workspace rail and the thread sidebar: the [`regions::ShellRegion`] that draws them
    /// renders through here. What the sidebar shows that changes the app (a held drop the server
    /// has shown through, the ranked message matches) is settled here, as it is drawn.
    pub(crate) fn render_sidebar_region(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        if !self.layout.sidebar_open {
            return div().into_any_element();
        }
        // What the sidebar draws that changes the app: a drop the server has shown through ends,
        // the search ranks what it found, and the shelf starts its scope.
        self.release_settled_drop();
        let search_text = self.sidebar_search_query(cx);
        if !search_text.trim().is_empty() {
            self.refresh_message_matches(&search_text);
        }
        let shelf_scope = self.settled_scope_key();
        let shelf_visible = self.sidebar.visible_count(&shelf_scope);
        let shelf_more = self.older_more_state();
        // A held row shows the lists as they would be with it dropped where it is.
        let drag_view = self.sidebar.drag.as_ref().map(|drag| {
            let projection = match &drag.target {
                Some(target) => conn_state::sidebar_drag::project(
                    &drag.id,
                    target,
                    &drag.pinned,
                    &drag.active,
                    &drag.settled,
                    // The held row shows in the shelf where it would settle, closed or not.
                    true,
                ),
                None => conn_state::sidebar_drag::Projection {
                    pinned: drag.pinned.clone(),
                    active: drag.active.clone(),
                    settled: drag.settled.clone(),
                },
            };
            (drag, drag.target.as_ref().map(|t| t.section), projection)
        });
        let draft_rows = self.sidebar_draft_rows(cx);
        let draft_environment_id = self.environment_id();
        let draft_sidebar = DraftSidebar {
            rows: draft_rows
                .iter()
                .map(|row| DraftRowView {
                    row,
                    project: self
                        .shell
                        .project_in_environment(Some(&draft_environment_id), &row.project_id),
                })
                .collect(),
            undo: self
                .discard_failure
                .map(UndoNotice::Failed)
                .or_else(|| self.discards.notice().map(UndoNotice::Undoable)),
            undo_focus: &self.undo_focus,
            unsent_threads: self.sidebar_unsent_threads(cx),
        };
        self.sidebar_jump_hints_shown = self.jump_hints_visible(window, cx);
        let jump_order = self.jump_hint_order(window, cx);
        let hover_open_for = self
            .thread_hover
            .open_for()
            .filter(|_| !self.thread_hover_suppressed());
        let hover_environment_label = self.hover_environment_label(hover_open_for);
        let hover_server_config = self.active_server_config();
        // A prefetched timeline can lag the shell. Only show a report for the same live run.
        let hover_executed_model = hover_open_for.and_then(|id| {
            let active = self.shell.find_thread(id)?.active_run_id.as_deref()?;
            let thread = self.thread(id)?;
            if thread.active_run_id()? != active {
                return None;
            }
            thread.active_executed_model().map(str::to_owned)
        });
        let machine_icons = self.linked.machine_icons();
        let turning = self.regions.sidebar_badges.clone();
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(render_thread_sidebar(
                &self.shell,
                &crate::sidebar::thread_list::SidebarAgents::from_subagents(
                    &self.shell,
                    |id| self.thread_subagents(id),
                    super::offline::offline_environments(
                        &self.linked,
                        &self.orbit.fleet,
                        &self.connection_watch,
                        self.connection.is_some().then_some(self.status.as_ref()),
                    ),
                ),
                &self.layout,
                &self.orbit.workspaces,
                self.active_workspace.as_deref(),
                &draft_sidebar,
                &SidebarMarks {
                    jump_order: &jump_order,
                    selection: &self.thread_selection,
                    shelf: crate::sidebar::thread_list::ShelfMarks {
                        expanded: self.sidebar.settled_expanded,
                        visible_count: shelf_visible,
                        more: shelf_more,
                    },
                    search: crate::sidebar::thread_list::SearchMarks {
                        order: &self.sidebar.search.order,
                        excerpts: &self.sidebar.search.excerpts,
                        matched_query: &self.sidebar.search.matched_query,
                        pending: self.sidebar.search.pending(),
                        failed: self.sidebar.search.failed(),
                    },
                    pending_drop: self
                        .sidebar
                        .pending_drop
                        .as_ref()
                        .map(|p| (&p.drop, &p.thread)),
                    drag: drag_view.as_ref().map(|(drag, target, projection)| {
                        let (tasks, active) = if drag.owns_tasks {
                            (&projection.active, &drag.resting)
                        } else {
                            (&drag.resting, &projection.active)
                        };
                        crate::sidebar::thread_list::DragMarks {
                            held: &drag.id,
                            from: drag.from,
                            target: *target,
                            pinned: &projection.pinned,
                            tasks,
                            active,
                            settled: &projection.settled,
                            owns_tasks: drag.owns_tasks,
                        }
                    }),
                    sweep: self.sidebar.sweep.as_ref().map(|sweep| {
                        crate::sidebar::thread_list::SweepMarks {
                            keys: &sweep.keys,
                            action: sweep.action,
                        }
                    }),
                },
                &self.sidebar_search_input,
                self.sidebar_search_highlight.as_deref(),
                self.renaming_thread_id
                    .as_deref()
                    .filter(|_| !self.rename_in_header),
                &self.rename_input,
                self.sidebar_filter_menu_open,
                self.project_icon_editor.as_ref(),
                &ThreadHoverView {
                    open_for: hover_open_for,
                    executed_model: hover_executed_model.as_deref(),
                    environment_label: hover_environment_label.as_deref(),
                    catalog: hover_server_config.catalog(),
                    origins: Some(self.linked.origins()),
                    machine_icons: &machine_icons,
                    primary_machine_icon: self.primary_machine_icon(),
                    rect: self.thread_hover.row_rect(),
                },
                &mut self.sidebar_tree,
                &turning,
                self.available_update.as_ref().map(|update| {
                    crate::sidebar::thread_list::SidebarUpdate {
                        update,
                        state: self.handover.state,
                    }
                }),
                &self.tokens,
                &self.geometry,
                window,
                cx,
            ))
            .into_any_element()
    }
}

impl Render for ConnMacApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.sync_details_task_history();
        self.sync_details_schedules(cx);
        RENDERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(any(test, feature = "badge-bench"))]
        crate::render_stats::rendered(|c| &mut c.root);
        // Another thread on screen drops the viewer, as web drops its preview.
        if self.image_viewer.as_ref().is_some_and(|viewer| {
            viewer.read(cx).thread_id() != self.layout.selected_thread_id.as_deref()
        }) {
            self.close_image_viewer(false, window, cx);
        }
        if self.diagram_viewer.as_ref().is_some_and(|viewer| {
            viewer.read(cx).thread_id() != self.layout.selected_thread_id.as_deref()
        }) {
            self.close_diagram_viewer(false, window, cx);
        }
        self.sync_thread_menu_focus(window, cx);
        self.sync_undo_notice_focus(window, cx);
        if self.layout.right_panel_open
            && self.layout.right_panel_tab == RightPanelTab::File
            && window.focused(cx).is_none()
        {
            self.focus_handle.focus(window, cx);
        }
        let viewport = window.viewport_size();
        let viewport_w = f32::from(viewport.width);
        let viewport_h = f32::from(viewport.height);
        let mut root = div()
            .id("conn-shell-root")
            .a11y_group("shell.root", "Conn workspace")
            .track_focus(&self.focus_handle)
            .capture_key_down(
                cx.listener(|app, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if std::mem::take(&mut app.keystroke_consumed) {
                        return;
                    }
                    if app.handle_image_viewer_key(event, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if app.handle_diagram_viewer_key(event, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if std::env::var_os("CONN_GPUI_FRAME_LOG").is_some() {
                        eprintln!(
                            "key: {:?} {:?}",
                            event.keystroke.modifiers, event.keystroke.key
                        );
                    }
                    if app.thread_traversal_key_down(event, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if app.handle_add_menu_key(event, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if app.handle_launcher_key(event, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if app.pick_question_option_from_idle_focus(event, window, cx) {
                        return;
                    }
                    if event.keystroke.key == "escape" && app.escape_shell_popovers(cx) {
                        app.return_details_focus(window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    // Escape drops a selection in the thread's text, and only then: with none, it
                    // goes on to whatever else wants it. An open message or link menu has it
                    // first, and closes without touching the selection.
                    if event.keystroke.key == "escape" && app.chat.read(cx).has_open_menu() {
                        return;
                    }
                    if crate::chat::selection::clear_on_escape(event, window, cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            .on_modifiers_changed(cx.listener(
                |app, event: &gpui_kit::ModifiersChangedEvent, window, cx| {
                    app.right_panel.update(cx, |panel, cx| {
                        panel.file_modifiers_changed(event.modifiers, window, cx)
                    });
                    app.modifiers_changed(&event.modifiers, window, cx);
                },
            ))
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|app, _, _window, cx| {
                    // A click outside open header popovers closes them (their triggers and items
                    // stop propagation).
                    let mut changed = false;
                    if app.panel_route_menu_open {
                        app.panel_route_menu_open = false;
                        changed = true;
                    }
                    if app.sidebar_filter_menu_open {
                        app.sidebar_filter_menu_open = false;
                        changed = true;
                    }
                    // A click outside the icon editor cancels it (no write); its own clicks
                    // stop propagation.
                    if app.project_icon_editor.take().is_some() {
                        changed = true;
                    }
                    changed |= app.dismiss_transient_popovers(cx);
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                gpui_kit::MouseButton::Right,
                cx.listener(|app, _, _window, cx| {
                    app.dismiss_transient_popovers(cx);
                }),
            )
            .on_action(cx.listener(|app, _: &ToggleSidebar, _window, cx| {
                app.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|app, _: &ToggleRightPanel, _window, cx| {
                app.toggle_right_panel(cx);
            }))
            .on_action(cx.listener(|app, _: &ToggleTerminal, window, cx| {
                app.toggle_terminal_drawer(window, cx);
            }))
            .on_action(cx.listener(|app, _: &FocusBrowserAddress, window, cx| {
                app.focus_shown_browser_address(window, cx);
            }))
            .on_action(cx.listener(|app, _: &NewRightPanelSurface, window, cx| {
                app.open_right_panel_add_menu(window, cx);
            }))
            .on_action(cx.listener(|app, _: &NewThread, window, cx| {
                app.start_general_draft(Some(window), cx).detach();
            }))
            .on_action(
                cx.listener(|app, _: &crate::palette::OpenCommandPalette, window, cx| {
                    if std::env::var_os("CONN_GPUI_FRAME_LOG").is_some() {
                        eprintln!("action: open command palette");
                    }
                    app.open_command_palette(window, cx);
                }),
            )
            .on_action(
                cx.listener(|app, _: &crate::settings::OpenSettings, window, cx| {
                    app.open_settings(window, cx);
                }),
            )
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .overflow_hidden()
            .bg(hsla(outer_shell_fill(&self.tokens)))
            .font_family(crate::shell::UI_FONT)
            .text_size(px(self.geometry.ui_font_size_px))
            .line_height(px(self.geometry.ui_line_height_px))
            .text_color(hsla(self.tokens.foreground));

        if std::mem::take(&mut self.reveal_open_row)
            && let Some(open) = self.layout.selected_thread_id.clone()
        {
            // The row is drawn by the end of this frame, which is when its place is known.
            let app = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = app.update(cx, |app, cx| {
                    app.sidebar_tree.reveal_row(&open);
                    cx.notify();
                });
            });
        }
        self.apply_restored_view(window, cx);
        self.apply_pending_go(window, cx);
        self.sync_sidebar_inputs(window, cx);
        let narrow = is_narrow(viewport_w);
        let maximized = self.layout.right_panel_open && self.right_panel_maximized;
        if self.sidebar_beside_chat(viewport_w) {
            let width = self.sidebar_effective_width(viewport_w);
            // A panel that fills the window has its tabs right after the thread list's header,
            // as the lab draws it.
            root = root
                .child(regions::sidebar_region(&self.regions.sidebar, width))
                .child(panel_gap(&self.tokens, &self.geometry, !maximized));
        }

        if !maximized {
            // The thread is laid out for the width it is drawn at, before it renders this frame.
            let chat_width = self.chat_column_width(viewport_w);
            let (left, right) = self.beside_chat(viewport_w).margins_px(&self.geometry);
            let card_width = chat_width - left - right;
            self.chat
                .update(cx, |chat, cx| chat.set_width(chat_width, card_width, cx));
            let under_side_cards =
                narrow && (self.layout.sidebar_open || self.layout.right_panel_open);
            let (chat_height, drawer_height) = self.chat_and_drawer_heights(viewport_h, cx);
            self.chat.update(cx, |chat, cx| {
                chat.set_height(chat_height, cx);
                chat.set_under_side_cards(under_side_cards, cx);
            });
            root = root.child(self.render_chat_column(
                (viewport_w, viewport_h),
                drawer_height,
                window.scale_factor(),
                cx,
            ));
        }

        // What a narrow window's side cards hide of the thread and the panel under them.
        let mut covered_chat = Vec::new();
        let mut covered_panel = Vec::new();
        if self.layout.right_panel_open {
            // An agent's conversation in the panel is laid out for the panel's width.
            if let Some(agent) = &self.task_agent {
                let width = self.right_panel_drawn_width(viewport_w);
                // It is read only and shows no request, which alone goes by the card's own width.
                agent
                    .chat
                    .update(cx, |chat, cx| chat.set_width(width, width, cx));
            }
            let column = self.render_right_panel_column(viewport_w, window, cx);
            root = if narrow && !maximized {
                let bounds = narrow_panel_bounds(viewport, &self.geometry);
                covered_chat.push(bounds);
                root.child(
                    narrow_overlay(&self.tokens, &self.geometry, OverlayEdge::Trailing, bounds)
                        .child(column),
                )
            } else {
                root.when(!maximized, |root| {
                    root.child(panel_gap(&self.tokens, &self.geometry, true))
                })
                .child(column)
            };
        }
        if narrow && self.layout.sidebar_open {
            let bounds = narrow_sidebar_bounds(viewport);
            covered_chat.push(bounds);
            covered_panel.push(bounds);
            root = root.child(
                narrow_overlay(&self.tokens, &self.geometry, OverlayEdge::Leading, bounds).child(
                    regions::sidebar_region(&self.regions.sidebar, f32::from(bounds.size.width)),
                ),
            );
        }
        if self.sidebar_beside_chat(viewport_w) {
            root = root.child(self.render_gap_handle(false, (viewport_w, viewport_h), window, cx));
        }
        if self.right_panel_beside_chat(viewport_w) {
            root = root.child(self.render_gap_handle(true, (viewport_w, viewport_h), window, cx));
        }

        // Every pointer press, release, move and scroll anywhere in the window is user activity
        // (the idle auto-reload clock, `conn_ui::activity`); the listeners only stamp the clock.
        root = root.child(input_activity_probe());
        root = root.children(self.render_panel_tab_menu_closer(cx));
        root = root.children(self.render_add_menu_closer(cx));

        // A row held or swept (`SidebarPointerSensor`): window-level capture listeners follow the
        // pointer over any surface, end the gesture on release, and `Escape` cancels it.
        if self.pointer_captured() {
            let entity = cx.entity().downgrade();
            root = root.child(
                gpui_kit::canvas(
                    |_, _, _| {},
                    move |_, (), window, _| {
                        let move_entity = entity.clone();
                        window.on_mouse_event(
                            move |event: &gpui_kit::MouseMoveEvent, phase, _window, cx| {
                                if phase != gpui_kit::DispatchPhase::Capture {
                                    return;
                                }
                                let _ = move_entity.update(cx, |app, cx| {
                                    if event.pressed_button == Some(gpui_kit::MouseButton::Left) {
                                        app.sidebar_pointer_moved(event.position, cx);
                                    } else {
                                        // The button went up where nothing saw it.
                                        app.cancel_pointer_gesture(cx);
                                    }
                                });
                            },
                        );
                        let up_entity = entity;
                        window.on_mouse_event(
                            move |_: &gpui_kit::MouseUpEvent, phase, _window, cx| {
                                if phase != gpui_kit::DispatchPhase::Capture {
                                    return;
                                }
                                let _ = up_entity.update(cx, |app, cx| {
                                    app.sidebar_pointer_released(false, cx);
                                });
                            },
                        );
                    },
                )
                .absolute()
                .size_full(),
            );
        }

        // Seam drag-resize (`SidebarRail`): window-level capture listeners follow the pointer
        // over any surface (terminal, browser) and end the drag on release, even off-window.
        if self.seam_drag.is_some() {
            let entity = cx.entity().downgrade();
            root = root.child(
                gpui_kit::canvas(
                    |_, _, _| {},
                    move |_, (), window, _| {
                        let move_entity = entity.clone();
                        window.on_mouse_event(
                            move |event: &gpui_kit::MouseMoveEvent, phase, _window, cx| {
                                if phase != gpui_kit::DispatchPhase::Capture {
                                    return;
                                }
                                let _ = move_entity.update(cx, |app, cx| {
                                    let Some(drag) = app.seam_drag else {
                                        return;
                                    };
                                    if event.pressed_button == Some(gpui_kit::MouseButton::Left) {
                                        app.apply_seam_drag(
                                            drag,
                                            f32::from(event.position.x),
                                            f32::from(event.position.y),
                                            (viewport_w, viewport_h),
                                            cx,
                                        );
                                    } else {
                                        app.seam_drag = None;
                                    }
                                    cx.notify();
                                });
                            },
                        );
                        let up_entity = entity.clone();
                        window.on_mouse_event(
                            move |_: &gpui_kit::MouseUpEvent, phase, _window, cx| {
                                if phase != gpui_kit::DispatchPhase::Capture {
                                    return;
                                }
                                let _ = up_entity.update(cx, |app, cx| {
                                    if let Some(drag) = app.seam_drag.take() {
                                        app.remember_seam_width(drag);
                                        app.save_thread_panels(cx);
                                        cx.notify();
                                    }
                                });
                            },
                        );
                    },
                )
                .absolute()
                .size_full(),
            );
        }

        // The root's overlays, drawn over everything else. Every one goes in this list: the
        // turning glyphs' Core Animation layers sit above every GPUI pixel, so they hide while
        // one is open (`overlay_guard_tests.rs` keeps it so).
        let mut overlays: Vec<gpui_kit::AnyElement> = Vec::new();
        if let Some(anchor) = &self.thread_menu
            && let Some(items) = self.thread_menu_items(anchor)
        {
            let anchor = anchor.clone();
            overlays.push(
                render_thread_action_menu(
                    &items,
                    &anchor,
                    viewport,
                    &self.thread_menu_focus,
                    &self.tokens,
                    cx,
                )
                .into_any_element(),
            );
        }
        overlays.extend(self.render_panel_tab_menu(cx));
        if let Some(viewer) = &self.image_viewer {
            overlays.push(crate::chat::image_viewer::render_overlay(viewer).into_any_element());
        }
        if let Some(viewer) = &self.diagram_viewer {
            overlays.push(crate::chat::diagram_viewer::render_overlay(viewer).into_any_element());
        }
        if let Some(modal) = &self.settings_modal {
            overlays.push(crate::settings::render_overlay(modal).into_any_element());
        }
        if let Some(palette) = &self.command_palette {
            overlays.push(crate::palette::render_overlay(palette).into_any_element());
        }

        // The turning glyphs, after every region and under the overlays. A closed sidebar paints
        // no badges: its slots are cleared so the host takes their layers away.
        if !self.layout.sidebar_open {
            self.regions.sidebar_badges.begin();
        }
        // These views are uncached. Clear even when closed or hidden behind another panel.
        self.regions.goal_glyph.begin();
        self.regions.chat_badges.begin();
        self.regions.task_badges.begin();
        self.regions.details_badges.begin();
        self.regions.details_cover.begin();
        for bounds in covered_chat {
            self.regions.goal_glyph.cover(bounds);
            self.regions.chat_badges.cover(bounds);
        }
        for bounds in covered_panel {
            self.regions.task_badges.cover(bounds);
        }
        let turning = &self.regions.turning;
        turning.read(cx).set_covered(!overlays.is_empty());
        root = root.child(turning.clone());
        // OVERLAYS: nothing is added to `root` below this line but `overlays`.
        root = root.children(overlays);

        root
    }
}
