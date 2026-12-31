//! The inline card for an MCP server that needs sign-in (`TimelineEntry::McpSignIn`), ported from
//! Upstream's `McpSignInAction`: **Sign in** starts `provider.mcpSignIn.start`; the user approves in
//! the browser and pastes the address it landed on, which `provider.mcpSignIn.complete` relays
//! to the provider. The notice is not blocking, so it stays in the timeline and not in the
//! request stack.

use conn_contract::{ProviderMcpSignInCompleteResult, ProviderMcpSignInStartResult};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div, px,
};

use super::card_face::{CARD_LINE_PX, CARD_TEXT_PX, CardFace, card_body, card_colors, card_shell};
use super::color::hsla;
use super::request_stack::{HOVER_PAD_PX, REQUEST_PAD_X_PX, REQUEST_PAD_Y_PX};
use super::{
    COMPOSER_TEXT_PX, ChatView, UI_FONT_PX, UI_LINE_HEIGHT_PX, ax_snippet, icons, now_epoch_ms,
};
use crate::a11y::ConnA11yExt as _;

const CALLBACK_PLACEHOLDER: &str = "http://localhost:…/callback?code=…";

/// One sign-in the user started from a card.
pub(super) struct McpSignInCard {
    pub(super) input: Entity<InputState>,
    pub(super) phase: McpSignInPhase,
    /// Which attempt this is, so a reply to a cancelled one is dropped.
    attempt: u64,
    _subscription: Subscription,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum McpSignInPhase {
    Starting,
    /// The browser page is ready; the card waits for the callback address.
    Ready {
        url: String,
        finishing: bool,
        error: Option<String>,
    },
    StartFailed(String),
}

/// The fields of a sign-in notice the card needs.
struct Notice {
    server: String,
    provider_thread_id: Option<String>,
}

fn signed_in_ms(at: Option<&str>) -> i64 {
    at.and_then(conn_state::parse_iso8601_epoch_ms)
        .unwrap_or_else(now_epoch_ms)
}

fn failure_text(err: &conn_client::ClientError, fallback: String) -> String {
    let message = crate::commands::format_client_error(err);
    if message.trim().is_empty() {
        fallback
    } else {
        message
    }
}

impl ChatView {
    fn mcp_environment(&self) -> String {
        self.environment_key.clone().unwrap_or_default()
    }

    fn mcp_notice(&self, entry_id: &str) -> Option<Notice> {
        self.cache.rows().iter().find_map(|row| match &row.entry {
            conn_state::TimelineEntry::McpSignIn {
                id,
                server,
                provider_thread_id,
                ..
            } if id == entry_id => Some(Notice {
                server: server.clone(),
                provider_thread_id: provider_thread_id.clone(),
            }),
            _ => None,
        })
    }

    /// True when a sign-in this session settles the notice.
    pub(super) fn mcp_signed_in(&self, server: &str, notice_at_ms: Option<i64>) -> bool {
        self.thread_id.as_deref().is_some_and(|thread_id| {
            self.mcp_sign_ins
                .is_signed_in(&self.mcp_environment(), thread_id, server, notice_at_ms)
        })
    }

    fn record_mcp_sign_in(&mut self, server: &str, at_ms: i64) {
        let Some(thread_id) = self.thread_id.clone() else {
            return;
        };
        let environment = self.mcp_environment();
        self.mcp_sign_ins
            .record(&environment, &thread_id, server, at_ms);
        // Every card for this server whose notice the sign-in covers is done.
        let settled: Vec<String> = self
            .cache
            .rows()
            .iter()
            .filter_map(|row| match &row.entry {
                conn_state::TimelineEntry::McpSignIn {
                    id,
                    server: notice_server,
                    notice_at_ms,
                    ..
                } if notice_server == server
                    && self.mcp_sign_ins.is_signed_in(
                        &environment,
                        &thread_id,
                        server,
                        *notice_at_ms,
                    ) =>
                {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        for id in settled {
            self.mcp_sign_in_cards.remove(&id);
        }
    }

    /// **Sign in** and **Try again**: asks the server for the provider's sign-in page.
    pub(super) fn start_mcp_sign_in(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (Some(connection), Some(thread_id)) = (self.connection.clone(), self.thread_id.clone())
        else {
            return;
        };
        let Some(Notice {
            server,
            provider_thread_id: Some(provider_thread_id),
        }) = self.mcp_notice(entry_id)
        else {
            return;
        };
        let Some(payload) =
            crate::commands::mcp_sign_in_start_payload(&thread_id, &provider_thread_id, &server)
        else {
            return;
        };
        let attempt = self.begin_mcp_sign_in(entry_id, window, cx);
        let entry_id = entry_id.to_owned();
        let epoch = self.card_epoch;
        cx.spawn(async move |this, cx| {
            let result = connection
                .call_json(crate::commands::PROVIDER_MCP_SIGN_IN_START, payload)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.card_epoch != epoch {
                    return;
                }
                let fallback = format!("Couldn't start the sign-in to {server}.");
                let result = match result {
                    Ok(value) => conn_contract::from_json::<ProviderMcpSignInStartResult>(value)
                        .map_err(|_| fallback),
                    Err(err) => Err(failure_text(&err, fallback)),
                };
                view.apply_mcp_start(&entry_id, attempt, &server, result, cx);
            });
        })
        .detach();
    }

    /// Opens the card's form in its starting phase and returns the attempt it belongs to.
    fn begin_mcp_sign_in(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> u64 {
        self.mcp_sign_in_attempts += 1;
        let attempt = self.mcp_sign_in_attempts;
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(CALLBACK_PLACEHOLDER));
        let id = entry_id.to_owned();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |view, _, event: &InputEvent, _, cx| match event {
                InputEvent::PressEnter { .. } => view.finish_mcp_sign_in(&id, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        self.mcp_sign_in_cards.insert(
            entry_id.to_owned(),
            McpSignInCard {
                input,
                phase: McpSignInPhase::Starting,
                attempt,
                _subscription: subscription,
            },
        );
        cx.notify();
        attempt
    }

    /// Takes the start reply: no page means the server is already signed in.
    pub(super) fn apply_mcp_start(
        &mut self,
        entry_id: &str,
        attempt: u64,
        server: &str,
        result: Result<ProviderMcpSignInStartResult, String>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(card) = self
            .mcp_sign_in_cards
            .get_mut(entry_id)
            .filter(|card| card.attempt == attempt)
        else {
            return;
        };
        match result {
            Ok(ProviderMcpSignInStartResult {
                authorization_url: Some(url),
                ..
            }) => {
                card.phase = McpSignInPhase::Ready {
                    url,
                    finishing: false,
                    error: None,
                };
            }
            Ok(ProviderMcpSignInStartResult {
                authorization_url: None,
                signed_in_at,
            }) => self.record_mcp_sign_in(server, signed_in_ms(signed_in_at.as_deref())),
            Err(message) => card.phase = McpSignInPhase::StartFailed(message),
        }
        cx.notify();
    }

    /// **Finish sign-in** and Enter: sends the pasted callback address.
    pub(super) fn finish_mcp_sign_in(&mut self, entry_id: &str, cx: &mut Context<'_, Self>) {
        let (Some(connection), Some(thread_id)) = (self.connection.clone(), self.thread_id.clone())
        else {
            return;
        };
        let Some(Notice {
            server,
            provider_thread_id: Some(provider_thread_id),
        }) = self.mcp_notice(entry_id)
        else {
            return;
        };
        let Some(card) = self.mcp_sign_in_cards.get_mut(entry_id) else {
            return;
        };
        let McpSignInPhase::Ready {
            finishing, error, ..
        } = &mut card.phase
        else {
            return;
        };
        if *finishing {
            return;
        }
        let callback_url = card.input.read(cx).value().to_string();
        let Some(payload) = crate::commands::mcp_sign_in_complete_payload(
            &thread_id,
            &provider_thread_id,
            &server,
            &callback_url,
        ) else {
            return;
        };
        *finishing = true;
        *error = None;
        let attempt = card.attempt;
        let entry_id = entry_id.to_owned();
        let epoch = self.card_epoch;
        cx.spawn(async move |this, cx| {
            let result = connection
                .call_json(crate::commands::PROVIDER_MCP_SIGN_IN_COMPLETE, payload)
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.card_epoch != epoch {
                    return;
                }
                let fallback = format!("Couldn't finish the sign-in to {server}.");
                let result = match result {
                    Ok(value) => conn_contract::from_json::<ProviderMcpSignInCompleteResult>(value)
                        .map_err(|_| fallback),
                    Err(err) => Err(failure_text(&err, fallback)),
                };
                view.apply_mcp_complete(&entry_id, attempt, &server, result, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Takes the complete reply. A failure keeps the page and the pasted address for a retry.
    pub(super) fn apply_mcp_complete(
        &mut self,
        entry_id: &str,
        attempt: u64,
        server: &str,
        result: Result<ProviderMcpSignInCompleteResult, String>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(card) = self
            .mcp_sign_in_cards
            .get_mut(entry_id)
            .filter(|card| card.attempt == attempt)
        else {
            return;
        };
        match result {
            Ok(done) => self.record_mcp_sign_in(server, signed_in_ms(Some(&done.signed_in_at))),
            Err(message) => {
                if let McpSignInPhase::Ready {
                    finishing, error, ..
                } = &mut card.phase
                {
                    *finishing = false;
                    *error = Some(message);
                }
            }
        }
        cx.notify();
    }

    /// **Cancel**: closes the form; a reply still on its way is dropped.
    pub(super) fn cancel_mcp_sign_in(&mut self, entry_id: &str, cx: &mut Context<'_, Self>) {
        if self.mcp_sign_in_cards.remove(entry_id).is_some() {
            cx.notify();
        }
    }

    pub(super) fn render_mcp_sign_in_card(
        &self,
        id: &str,
        server: &str,
        message: &str,
        provider_thread_id: Option<&str>,
        notice_at_ms: Option<i64>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let muted = hsla(self.tokens.muted_foreground);
        let ax_id = SharedString::from(format!("chat.mcp-sign-in.{id}"));
        if self.mcp_signed_in(server, notice_at_ms) {
            return div()
                .id(SharedString::from(format!("mcp-sign-in-{id}")))
                .a11y_group(ax_id, format!("{server}: signed in"))
                .test_support()
                .w_full()
                .min_w_0()
                .child(
                    self.work_log_line(
                        &format!("mcp-sign-in-{id}"),
                        icons::CHECK,
                        &format!("{server} · Signed in"),
                        false,
                        false,
                    )
                    .text_color(muted),
                )
                .into_any_element();
        }

        let fg = hsla(self.tokens.foreground);
        let colors = card_colors(&self.tokens, CardFace::Tinted);
        let header = self.request_header(
            icons::ERROR_CIRCLE,
            hsla(self.tokens.warning),
            &format!("{server} needs sign-in"),
        );

        let text = |content: String, color| {
            div()
                .min_w_0()
                .text_size(px(CARD_TEXT_PX))
                .line_height(px(CARD_LINE_PX))
                .text_color(color)
                .child(content)
        };
        let error_text = |content: &str| {
            div()
                .text_size(px(UI_FONT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(hsla(self.tokens.destructive))
                .child(content.to_owned())
        };

        let can_start = self.connected && provider_thread_id.is_some();
        let mut body = card_body(colors)
            .flex()
            .flex_col()
            .gap(px(10.0))
            .px(px(REQUEST_PAD_X_PX))
            .py(px(REQUEST_PAD_Y_PX))
            .child(text(message.to_owned(), muted));

        let button = |key: &str, label: &str, enabled: bool| {
            self.request_button(
                format!("mcp-{key}-{id}"),
                format!("chat.mcp-sign-in.{id}.{key}"),
                label,
                "accept",
                enabled,
            )
            .test_support()
        };
        let cancel = {
            let entry = id.to_owned();
            self.request_text_action(
                format!("mcp-cancel-{id}"),
                format!("chat.mcp-sign-in.{id}.cancel"),
                "Cancel",
                "Cancel",
                true,
            )
            .test_support()
            .on_click(cx.listener(move |view, _, _, cx| view.cancel_mcp_sign_in(&entry, cx)))
            .into_any_element()
        };

        let actions = match self.mcp_sign_in_cards.get(id).map(|card| &card.phase) {
            None => {
                let entry = id.to_owned();
                let start = button("start", "Sign in", can_start).when(can_start, |button| {
                    button.on_click(cx.listener(move |view, _, window, cx| {
                        view.start_mcp_sign_in(&entry, window, cx);
                    }))
                });
                Self::request_actions(None, Some(start.into_any_element()))
            }
            Some(McpSignInPhase::Starting) => {
                body = body.child(text("Starting sign-in…".to_owned(), muted));
                Self::request_actions(Some(cancel), None)
            }
            Some(McpSignInPhase::StartFailed(message)) => {
                let entry = id.to_owned();
                body = body.child(error_text(message));
                let retry = button("retry", "Try again", can_start).when(can_start, |button| {
                    button.on_click(cx.listener(move |view, _, window, cx| {
                        view.start_mcp_sign_in(&entry, window, cx);
                    }))
                });
                Self::request_actions(Some(cancel), Some(retry.into_any_element()))
            }
            Some(McpSignInPhase::Ready {
                url,
                finishing,
                error,
            }) => {
                let finishing = *finishing;
                let has_value = self
                    .mcp_sign_in_cards
                    .get(id)
                    .is_some_and(|card| !card.input.read(cx).value().trim().is_empty());
                let open_url = url.clone();
                let links = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    // The button's words start on the text line.
                    .ml(px(-HOVER_PAD_PX))
                    .child(
                        self.open_page_action(format!("mcp-open-{id}"))
                            .on_click(move |_, _, cx| {
                                // A hostile MCP server could hand back any scheme; open only web pages.
                                if is_web_url(&open_url) {
                                    cx.open_url(&open_url);
                                }
                            })
                            .test_support(),
                    )
                    .child(self.render_copy_button(
                        &format!("mcp-link-{id}"),
                        "Copy link",
                        url.clone(),
                        cx,
                    ));
                body = body
                    .child(text(
                        "Approve access in your browser, then paste the address it landed on here."
                            .to_owned(),
                        fg,
                    ))
                    .child(links);
                if let Some(card) = self.mcp_sign_in_cards.get(id) {
                    body = body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .child(Input::new(&card.input).disabled(finishing)),
                    );
                }
                if let Some(error) = error {
                    body = body.child(error_text(error));
                }
                let entry = id.to_owned();
                let ready = has_value && !finishing;
                let label = if finishing {
                    "Finishing…"
                } else {
                    "Finish sign-in"
                };
                let finish = button("finish", label, ready).when(ready, |button| {
                    button.on_click(cx.listener(move |view, _, _, cx| {
                        view.finish_mcp_sign_in(&entry, cx);
                    }))
                });
                Self::request_actions(Some(cancel), Some(finish.into_any_element()))
            }
        };

        let card = div()
            .id(SharedString::from(format!("mcp-sign-in-{id}")))
            .a11y_group(
                ax_id,
                format!("{server} needs sign-in: {}", ax_snippet(message)),
            )
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                // As wide as the composer, so its text line is the composer's and the messages'.
                card_shell(colors)
                    .mx(px(-COMPOSER_TEXT_PX))
                    .child(header)
                    .child(body)
                    .child(actions),
            )
            .test_support();
        card.into_any_element()
    }
}

#[cfg(test)]
impl ChatView {
    /// Starts the sign-in of `entry_id` and lets its start fail, so the card offers a retry.
    pub(super) fn fail_mcp_start_for_test(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let attempt = self.begin_mcp_sign_in(entry_id, window, cx);
        let failed = Err("Couldn't start the sign-in.".to_owned());
        self.apply_mcp_start(entry_id, attempt, "linear", failed, cx);
    }

    /// Starts the sign-in of `entry_id` and gets its page, as a successful start does.
    pub(super) fn ready_mcp_sign_in_for_test(
        &mut self,
        entry_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let attempt = self.begin_mcp_sign_in(entry_id, window, cx);
        let page = ProviderMcpSignInStartResult {
            authorization_url: Some("https://auth.example.com/authorize".to_owned()),
            signed_in_at: None,
        };
        self.apply_mcp_start(entry_id, attempt, "linear", Ok(page), cx);
    }
}

/// Whether `url` is an http(s) address, the only kind the sign-in button opens.
fn is_web_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use conn_contract::{ProviderMcpSignInCompleteResult, ProviderMcpSignInStartResult};
    use conn_state::{ItemStatus, ThreadState, TimelineEntry};
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    use super::super::ChatView;
    use super::McpSignInPhase;
    use crate::app::ConnMacApp;

    #[test]
    fn sign_in_button_opens_only_web_urls() {
        assert!(super::is_web_url("https://auth.example.com/authorize?x=1"));
        assert!(super::is_web_url("HTTP://localhost:1455/callback"));
        assert!(!super::is_web_url("file:///etc/passwd"));
        assert!(!super::is_web_url("javascript:alert(1)"));
        assert!(!super::is_web_url("vscode://open"));
        assert!(!super::is_web_url(""));
    }

    const THREAD: &str = "thread-selected";
    const SIGNED_IN_AT: &str = "2026-11-22T10:00:10.000Z";

    fn sign_in(id: &str, server: &str, at: &str) -> TimelineEntry {
        TimelineEntry::McpSignIn {
            id: id.to_owned(),
            server: server.to_owned(),
            message: format!("The {server} MCP server requires OAuth reauthentication."),
            provider_thread_id: Some("provider-thread".to_owned()),
            notice_at_ms: conn_state::parse_iso8601_epoch_ms(at),
        }
    }

    fn thread() -> ThreadState {
        let mut thread = ThreadState::new(THREAD);
        thread.synchronized = true;
        thread.entries = vec![
            TimelineEntry::Assistant {
                id: "answer-1".to_owned(),
                markdown: "Paragraph that marks the timeline's left edge.".to_owned(),
                streaming: false,
                created_at: None,
                run_id: Some("run-1".to_owned()),
                status: ItemStatus::Completed,
            },
            sign_in("auth-old", "linear", "2026-11-22T10:00:00.000Z"),
            sign_in("auth-1", "linear", "2026-11-22T10:00:05.000Z"),
            sign_in("auth-github", "github", "2026-11-22T10:00:05.000Z"),
            sign_in("auth-new", "linear", "2026-11-22T10:00:20.000Z"),
        ];
        thread
    }

    fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>, Entity<ChatView>) {
        let (window, app) = crate::ui_tests::mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
                app.set_thread_for_test(THREAD.to_owned(), thread(), cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        settle(cx, window);
        (window, app, chat)
    }

    fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
        cx.run_until_parked();
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, window, cx| window.render_frame(cx));
            cx.run_until_parked();
        }
    }

    fn has_label(cx: &mut TestAppContext, window: AnyWindowHandle, label: &str) -> bool {
        cx.update_window(window, |_, window, _| {
            window.try_find_by_label(label).is_some()
        })
        .expect("a window")
    }

    /// True when an element whose own id is `id` is on screen.
    fn shows(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
        cx.update_window(window, |_, window, _| {
            window.elements().iter().any(|element| {
                element
                    .path()
                    .last()
                    .is_some_and(|last| last.to_string() == id)
            })
        })
        .expect("a window")
    }

    fn begin(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        chat: &Entity<ChatView>,
        id: &str,
    ) -> u64 {
        cx.update_window(window, |_, window, cx| {
            chat.update(cx, |view, cx| view.begin_mcp_sign_in(id, window, cx))
        })
        .expect("a window")
    }

    fn phase(cx: &mut TestAppContext, chat: &Entity<ChatView>, id: &str) -> Option<McpSignInPhase> {
        cx.read(|cx| {
            chat.read(cx)
                .mcp_sign_in_cards
                .get(id)
                .map(|card| card.phase.clone())
        })
    }

    fn ready(url: &str) -> Result<ProviderMcpSignInStartResult, String> {
        Ok(ProviderMcpSignInStartResult {
            authorization_url: Some(url.to_owned()),
            signed_in_at: None,
        })
    }

    #[gpui_kit::test]
    fn a_sign_in_notice_is_a_card_on_the_text_column(cx: &mut TestAppContext) {
        let (window, _, _) = mount(cx);
        assert!(
            shows(cx, window, "mcp-start-auth-1"),
            "the card offers sign-in"
        );
        cx.update_window(window, |_, window, _| {
            let text = window.find("assistant-text-answer-1").bounds();
            let card = window.find("mcp-sign-in-auth-1").bounds();
            assert!(
                f32::from((card.left() - text.left()).abs()) < 0.5,
                "card at {:?}, text at {:?}",
                card.left(),
                text.left()
            );
            assert!(
                f32::from((card.right() - text.right()).abs()) < 0.5,
                "the card spans the text column"
            );
        })
        .expect("a window");
    }

    #[gpui_kit::test]
    fn a_finished_sign_in_settles_older_notices_and_a_newer_one_asks_again(
        cx: &mut TestAppContext,
    ) {
        let (window, _, chat) = mount(cx);
        let attempt = begin(cx, window, &chat, "auth-1");
        settle(cx, window);
        assert_eq!(phase(cx, &chat, "auth-1"), Some(McpSignInPhase::Starting));
        assert!(
            has_label(cx, window, "Cancel"),
            "a starting sign-in can be cancelled"
        );

        chat.update(cx, |view, cx| {
            view.apply_mcp_start(
                "auth-1",
                attempt,
                "linear",
                ready("https://auth.example/x"),
                cx,
            );
        });
        settle(cx, window);
        assert!(has_label(cx, window, "Open sign-in page"));
        assert!(has_label(cx, window, "Copy link"));
        assert!(has_label(cx, window, "Finish sign-in"));

        // A rejected callback keeps the page so the user can paste again.
        chat.update(cx, |view, cx| {
            view.apply_mcp_complete(
                "auth-1",
                attempt,
                "linear",
                Err("Couldn't finish the sign-in to linear.".to_owned()),
                cx,
            );
        });
        assert_eq!(
            phase(cx, &chat, "auth-1"),
            Some(McpSignInPhase::Ready {
                url: "https://auth.example/x".to_owned(),
                finishing: false,
                error: Some("Couldn't finish the sign-in to linear.".to_owned()),
            })
        );

        chat.update(cx, |view, cx| {
            view.apply_mcp_complete(
                "auth-1",
                attempt,
                "linear",
                Ok(ProviderMcpSignInCompleteResult {
                    signed_in_at: SIGNED_IN_AT.to_owned(),
                }),
                cx,
            );
        });
        settle(cx, window);
        assert_eq!(phase(cx, &chat, "auth-1"), None);
        for id in ["auth-1", "auth-old"] {
            assert!(
                shows(cx, window, &format!("mcp-sign-in-{id}")),
                "{id} still shows"
            );
            assert!(
                !shows(cx, window, &format!("mcp-start-{id}")),
                "{id} settled: no Sign in"
            );
        }
        assert!(
            shows(cx, window, "mcp-start-auth-new"),
            "a newer one asks again"
        );
        assert!(
            shows(cx, window, "mcp-start-auth-github"),
            "another server asks still"
        );
        let settled = |chat: &ChatView, server: &str, at: &str| {
            chat.mcp_signed_in(server, conn_state::parse_iso8601_epoch_ms(at))
        };
        cx.read(|cx| {
            let chat = chat.read(cx);
            assert!(
                settled(chat, "linear", "2026-11-22T10:00:00.000Z"),
                "older notice"
            );
            assert!(
                settled(chat, "linear", "2026-11-22T10:00:05.000Z"),
                "this notice"
            );
            assert!(
                !settled(chat, "linear", "2026-11-22T10:00:20.000Z"),
                "newer notice"
            );
            assert!(
                !settled(chat, "github", "2026-11-22T10:00:05.000Z"),
                "other server"
            );
        });
    }

    /// The page's button opens the address the server gave, and only a web address.
    #[gpui_kit::test]
    fn the_ready_card_opens_only_a_web_page(cx: &mut TestAppContext) {
        for (url, opened) in [
            ("file:///etc/passwd", None),
            ("https://auth.example/x", Some("https://auth.example/x")),
        ] {
            let (window, _, chat) = mount(cx);
            let attempt = begin(cx, window, &chat, "auth-1");
            chat.update(cx, |view, cx| {
                view.apply_mcp_start("auth-1", attempt, "linear", ready(url), cx);
            });
            settle(cx, window);
            cx.update_window(window, |_, window, cx| {
                window.click("mcp-open-auth-1", cx);
            })
            .expect("a window");
            assert_eq!(cx.opened_url().as_deref(), opened, "{url}");
        }
    }

    #[gpui_kit::test]
    fn a_start_with_no_page_means_already_signed_in(cx: &mut TestAppContext) {
        let (window, _, chat) = mount(cx);
        let attempt = begin(cx, window, &chat, "auth-github");
        chat.update(cx, |view, cx| {
            view.apply_mcp_start(
                "auth-github",
                attempt,
                "github",
                Ok(ProviderMcpSignInStartResult {
                    authorization_url: None,
                    signed_in_at: Some(SIGNED_IN_AT.to_owned()),
                }),
                cx,
            );
        });
        settle(cx, window);
        assert_eq!(phase(cx, &chat, "auth-github"), None);
        assert!(has_label(cx, window, "github: signed in"));
    }

    #[gpui_kit::test]
    fn a_failed_start_offers_a_retry(cx: &mut TestAppContext) {
        let (window, _, chat) = mount(cx);
        let attempt = begin(cx, window, &chat, "auth-1");
        chat.update(cx, |view, cx| {
            view.apply_mcp_start(
                "auth-1",
                attempt,
                "linear",
                Err("Couldn't start the sign-in to linear.".to_owned()),
                cx,
            );
        });
        settle(cx, window);
        assert!(has_label(cx, window, "Try again"));
    }

    #[gpui_kit::test]
    fn a_reply_to_a_cancelled_or_replaced_attempt_is_dropped(cx: &mut TestAppContext) {
        let (window, _, chat) = mount(cx);
        let first = begin(cx, window, &chat, "auth-1");
        chat.update(cx, |view, cx| view.cancel_mcp_sign_in("auth-1", cx));
        chat.update(cx, |view, cx| {
            view.apply_mcp_start("auth-1", first, "linear", ready("https://a"), cx);
        });
        assert_eq!(
            phase(cx, &chat, "auth-1"),
            None,
            "a cancelled sign-in stays closed"
        );

        let first = begin(cx, window, &chat, "auth-1");
        let second = begin(cx, window, &chat, "auth-1");
        chat.update(cx, |view, cx| {
            view.apply_mcp_start("auth-1", first, "linear", ready("https://a"), cx);
        });
        assert_eq!(phase(cx, &chat, "auth-1"), Some(McpSignInPhase::Starting));
        chat.update(cx, |view, cx| {
            view.apply_mcp_start("auth-1", second, "linear", ready("https://b"), cx);
        });
        assert!(matches!(
            phase(cx, &chat, "auth-1"),
            Some(McpSignInPhase::Ready { url, .. }) if url == "https://b"
        ));
    }

    #[gpui_kit::test]
    fn a_sign_in_survives_a_thread_switch_but_an_open_form_does_not(cx: &mut TestAppContext) {
        let (window, app, chat) = mount(cx);
        let attempt = begin(cx, window, &chat, "auth-github");
        chat.update(cx, |view, cx| {
            view.apply_mcp_complete(
                "auth-github",
                attempt,
                "github",
                Ok(ProviderMcpSignInCompleteResult {
                    signed_in_at: SIGNED_IN_AT.to_owned(),
                }),
                cx,
            );
        });
        begin(cx, window, &chat, "auth-new");

        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test(
                    "thread-other".to_owned(),
                    ThreadState::new("thread-other"),
                    cx,
                );
            });
        });
        settle(cx, window);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test(THREAD.to_owned(), thread(), cx)
            });
        });
        settle(cx, window);
        assert_eq!(phase(cx, &chat, "auth-new"), None, "the open form closed");
        assert!(has_label(cx, window, "github: signed in"));
    }
}
