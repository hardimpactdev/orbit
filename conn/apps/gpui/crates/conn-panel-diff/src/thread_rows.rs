//! The review threads of a pull request file inside the Diff panel: their load, rows, reply
//! fields and the reply, resolve and comment-page actions.
//!
//! [`ReviewThreadsState`] keeps the threads, drafts and in-flight changes; this module only
//! starts its actions on the [`PullRequestThreadsLoader`] of the shown pull request and hands
//! the results back. Every result is checked against the review epoch and the state's own
//! generation, so a result of an earlier load, file or revision is dropped.

use conn_contract::{PullRequestDiffSide, PullRequestReviewThread};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, ElementId, Entity, FontWeight, ListOffset, Role, SharedString, Window,
    div, px,
};

use conn_state::diff_parser::DiffFile;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::CARD_RADIUS_PX;

use crate::review_threads::{
    MutationRequest, PullRequestThreadsLoader, ReviewThreadError, ThreadsLoad, UnplacedReason,
};
use crate::{
    DiffLoadState, DiffPalette, DiffPanel, DiffRow, PullRequestDiffSource, ReviewThreadsState,
    ThreadSlot, UI_LINE_HEIGHT_PX, UI_TEXT_PX,
};

const BUTTON_HEIGHT_PX: f32 = 24.0;

impl DiffPanel {
    /// The review threads of the pull request file on show, when it shows with a threads loader.
    #[must_use]
    pub fn review_threads(&self) -> Option<&ReviewThreadsState> {
        self.review.as_ref()
    }

    /// Forgets the review state and its reply fields, as the pull request closes or loses its
    /// threads loader.
    pub(crate) fn drop_review(&mut self) {
        if self.review.take().is_some() {
            self.review_epoch = self.review_epoch.wrapping_add(1);
        }
        self.reply_inputs.clear();
        // The pending review itself stays in `review_drafts` for when this pull request opens
        // again; only its fields go.
        self.clear_review_inputs();
    }

    /// Makes every thread result and change begun so far stale, before `source` loads. Drafts
    /// stay when the pull request file is the same.
    pub(crate) fn rebind_review(&mut self, source: &PullRequestDiffSource) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.rebind(source.clone());
        self.reply_inputs
            .retain(|thread_id, _| !review.draft(thread_id).is_empty());
        if self.draft_inputs_key.as_ref() != Some(&crate::PullRequestKey::of(source)) {
            self.clear_review_inputs();
        }
    }

    /// The threads loader, pinned source and loaded file a thread action runs on.
    fn thread_context(
        &self,
    ) -> Result<(PullRequestThreadsLoader, PullRequestDiffSource, DiffFile), ReviewThreadError>
    {
        let loader = self
            .pull_request
            .as_ref()
            .and_then(|view| view.threads.clone())
            .ok_or(ReviewThreadError::Stale)?;
        let review = self.review.as_ref().ok_or(ReviewThreadError::Stale)?;
        let DiffLoadState::Loaded(files) = &self.state else {
            return Err(ReviewThreadError::Stale);
        };
        let file = files.first().cloned().ok_or(ReviewThreadError::Stale)?;
        Ok((loader, review.source().clone(), file))
    }

    /// Whether a result begun in `epoch` on `source` may still be handed to the review state.
    pub(crate) fn review_is_current(&self, epoch: u64, source: &PullRequestDiffSource) -> bool {
        self.review_epoch == epoch
            && self
                .review
                .as_ref()
                .is_some_and(|review| review.source() == source)
    }

    /// (Re)loads the review threads of the loaded pull request file.
    pub(crate) fn load_review_threads(&mut self, cx: &mut Context<'_, Self>) {
        let Ok((loader, source, file)) = self.thread_context() else {
            return;
        };
        let Some(review) = self.review.as_mut() else {
            return;
        };
        let ticket = review.begin_load();
        let epoch = self.review_epoch;
        self.rebuild_rows_keeping_scroll();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = loader.load(&source, &file).await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.review_is_current(epoch, &source) {
                    return;
                }
                let applied = panel
                    .review
                    .as_mut()
                    .is_some_and(|review| review.finish_load(ticket, result));
                if applied {
                    panel.sync_reply_inputs(cx);
                    panel.rebuild_rows_keeping_scroll();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Replaces a thread's unsent reply. The reply field shows it on the next render.
    pub fn set_review_reply_draft(
        &mut self,
        thread_id: &str,
        text: impl Into<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(review) = self.review.as_mut() else {
            return;
        };
        review.set_draft(thread_id, text.into());
        self.reply_inputs.remove(thread_id);
        cx.notify();
    }

    /// Sends a thread's draft as a reply, then refreshes the threads. The draft stays until the
    /// reply is written; a refusal or failure keeps it and shows why on the thread.
    ///
    /// # Errors
    ///
    /// Refuses before anything is sent when no threads are loaded, the thread is unknown or
    /// busy, the pull request was read without a provider account, or the draft is blank.
    pub fn submit_review_reply(
        &mut self,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), ReviewThreadError> {
        let context = self.thread_context();
        let review = self.review.as_mut().ok_or(ReviewThreadError::Stale)?;
        let request = review.begin_reply(thread_id);
        self.run_mutation(context, request, cx)
    }

    /// Resolves (`true`) or reopens a thread, then refreshes the threads.
    ///
    /// # Errors
    ///
    /// As [`Self::submit_review_reply`], and [`ReviewThreadError::NotPermitted`] when the
    /// provider says this account cannot resolve the thread.
    pub fn set_review_thread_resolved(
        &mut self,
        thread_id: &str,
        resolved: bool,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), ReviewThreadError> {
        let context = self.thread_context();
        let review = self.review.as_mut().ok_or(ReviewThreadError::Stale)?;
        let request = review.begin_set_resolved(thread_id, resolved);
        self.run_mutation(context, request, cx)
    }

    fn run_mutation(
        &mut self,
        context: Result<
            (PullRequestThreadsLoader, PullRequestDiffSource, DiffFile),
            ReviewThreadError,
        >,
        request: Result<MutationRequest, ReviewThreadError>,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), ReviewThreadError> {
        // The state recorded a refusal on the thread; show it.
        self.rebuild_rows_keeping_scroll();
        cx.notify();
        let request = request?;
        let (loader, source, file) = match context {
            Ok(context) => context,
            Err(error) => {
                if let Some(review) = self.review.as_mut() {
                    review.finish_mutation(
                        &request,
                        crate::review_threads::MutationOutcome::Refused(error.clone()),
                    );
                }
                self.rebuild_rows_keeping_scroll();
                return Err(error);
            }
        };
        let epoch = self.review_epoch;
        cx.spawn(async move |this, cx| {
            let outcome = loader.mutate(&source, &file, &request).await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.review_is_current(epoch, &source) {
                    return;
                }
                if let Some(review) = panel.review.as_mut() {
                    review.finish_mutation(&request, outcome);
                }
                panel.sync_reply_inputs(cx);
                panel.rebuild_rows_keeping_scroll();
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    /// Reads the next page of a thread's comments.
    ///
    /// # Errors
    ///
    /// Refuses when no threads are loaded, the thread is unknown or it has no further page.
    pub fn load_more_review_comments(
        &mut self,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), ReviewThreadError> {
        let (loader, source, _) = self.thread_context()?;
        let review = self.review.as_ref().ok_or(ReviewThreadError::Stale)?;
        let request = review.begin_comments_page(thread_id)?;
        let epoch = self.review_epoch;
        cx.spawn(async move |this, cx| {
            let result = loader.comments_page(&source, &request).await;
            let _ = this.update(cx, |panel, cx| {
                if !panel.review_is_current(epoch, &source) {
                    return;
                }
                if let Some(review) = panel.review.as_mut() {
                    review.finish_comments_page(&request, result);
                }
                panel.rebuild_rows_keeping_scroll();
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    /// Drops the reply field of each thread whose draft a written reply cleared, so it comes
    /// back empty. Fields of refused replies keep their text.
    pub(crate) fn sync_reply_inputs(&mut self, cx: &Context<'_, Self>) {
        let Some(review) = self.review.as_ref() else {
            self.reply_inputs.clear();
            return;
        };
        self.reply_inputs.retain(|thread_id, (input, _)| {
            !review.draft(thread_id).is_empty() || input.read(cx).value().is_empty()
        });
    }

    /// Rebuilds the rows (threads come and go) and keeps the row at the top of the viewport
    /// there, so a refresh after a reply does not jump to the top of the file.
    pub(crate) fn rebuild_rows_keeping_scroll(&mut self) {
        let top = self.list_state.logical_scroll_top();
        let anchor = self.rows.get(top.item_ix).copied();
        self.rebuild_rows();
        let found = anchor.and_then(|anchor| self.rows.iter().position(|row| *row == anchor));
        if let Some(item_ix) = found {
            self.list_state.scroll_to(ListOffset {
                item_ix,
                offset_in_item: top.offset_in_item,
            });
        }
    }

    fn reply_input(
        &mut self,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<InputState> {
        if let Some((input, _)) = self.reply_inputs.get(thread_id) {
            return input.clone();
        }
        let draft = self
            .review
            .as_ref()
            .map(|review| review.draft(thread_id).to_owned())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Reply…")
                .default_value(draft)
        });
        let id = thread_id.to_owned();
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |panel, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    if let Some(review) = panel.review.as_mut() {
                        review.set_draft(&id, text);
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    // A refusal is recorded on the thread and shown there.
                    let _ = panel.submit_review_reply(&id, cx);
                }
                InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        self.reply_inputs
            .insert(thread_id.to_owned(), (input.clone(), subscription));
        input
    }

    /// One review thread card: its comments, more comments, reply field and resolve control.
    pub(crate) fn render_thread_row(
        &mut self,
        slot: ThreadSlot,
        pal: &DiffPalette,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(layout) = self.review.as_ref().and_then(ReviewThreadsState::layout) else {
            return div().into_any_element();
        };
        let (thread, unplaced) = match slot {
            ThreadSlot::Placed(index) => match layout.placed.get(index) {
                Some(placed) => (placed.thread.clone(), None),
                None => return div().into_any_element(),
            },
            ThreadSlot::Unplaced(index) => match layout.unplaced.get(index) {
                Some(unplaced) => (unplaced.thread.clone(), Some(unplaced.reason.clone())),
                None => return div().into_any_element(),
            },
        };
        let Some(review) = self.review.as_ref() else {
            return div().into_any_element();
        };
        let pending = review.is_pending(&thread.id);
        let error = review.error(&thread.id).map(ToString::to_string);
        let can_write = review
            .source()
            .expected_account_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        let has_draft = !review.draft(&thread.id).trim().is_empty();
        let input = can_write.then(|| self.reply_input(&thread.id, window, cx));

        let ax = format!("panel.diff.thread.{}", thread.id);
        let mut card = v_flex()
            .id(ElementId::Name(SharedString::from(ax.clone())))
            .a11y_group(ax.clone(), thread_label(&thread, unplaced.as_ref()))
            .test_support()
            .w_full()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(CARD_RADIUS_PX))
            .border_1()
            .border_color(pal.divider)
            .bg(pal.card_bg)
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(pal.ui_fg)
            .child(thread_heading(&thread, unplaced.as_ref(), pal));

        for comment in &thread.comments {
            let author = comment
                .author
                .as_ref()
                .map_or("Unknown", |author| author.login.as_str())
                .to_owned();
            card = card.child(
                v_flex()
                    .w_full()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.ui_fg)
                            .child(author),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_color(pal.ui_fg)
                            .child(comment.body.clone()),
                    ),
            );
        }

        if thread
            .next_comments_cursor
            .as_deref()
            .is_some_and(|cursor| !cursor.is_empty())
        {
            let id = thread.id.clone();
            card = card.child(thread_button(
                format!("{ax}.more"),
                "Load more comments",
                true,
                pal,
                cx.listener(move |panel, _, _, cx| {
                    // A refusal is recorded on the thread and shown there.
                    let _ = panel.load_more_review_comments(&id, cx);
                }),
            ));
        }

        if let Some(error) = error {
            card = card.child(
                div()
                    .id(ElementId::Name(SharedString::from(format!("{ax}.error"))))
                    .a11y(Role::Alert, format!("{ax}.error"), error.clone())
                    .text_color(pal.removed)
                    .child(error),
            );
        }

        if let Some(input) = input {
            let reply_id = thread.id.clone();
            let mut controls = h_flex()
                .w_full()
                .gap(px(6.0))
                .child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!("{ax}.reply"))))
                        .a11y_group(format!("{ax}.reply"), "Reply")
                        .flex_1()
                        .min_w_0()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(pal.divider)
                        .px(px(8.0))
                        .py(px(2.0))
                        .child(
                            Input::new(&input)
                                .appearance(false)
                                .text_size(px(UI_TEXT_PX)),
                        ),
                )
                .child(thread_button(
                    format!("{ax}.reply-send"),
                    if pending { "Sending…" } else { "Reply" },
                    !pending && has_draft,
                    pal,
                    cx.listener(move |panel, _, _, cx| {
                        let _ = panel.submit_review_reply(&reply_id, cx);
                    }),
                ));
            // Shown unless the provider said this account may not resolve the thread.
            if thread.can_resolve != Some(false) {
                let id = thread.id.clone();
                let resolved = thread.is_resolved;
                controls = controls.child(thread_button(
                    format!("{ax}.resolve"),
                    if resolved { "Unresolve" } else { "Resolve" },
                    !pending,
                    pal,
                    cx.listener(move |panel, _, _, cx| {
                        let _ = panel.set_review_thread_resolved(&id, !resolved, cx);
                    }),
                ));
            }
            card = card.child(controls);
        } else {
            card = card.child(
                div()
                    .text_color(pal.muted)
                    .child("Read without a provider account, so replies and resolving are off."),
            );
        }

        div()
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .child(card)
            .into_any_element()
    }

    /// The threads' load state, a truncation note and the heading of the unplaced threads.
    pub(crate) fn render_threads_status(
        &self,
        pal: &DiffPalette,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(review) = self.review.as_ref() else {
            return div().into_any_element();
        };
        let mut status = v_flex()
            .id("panel-diff-threads-status")
            .a11y_group("panel.diff.threads.status", "Review threads")
            .w_full()
            .gap(px(4.0))
            .px(px(16.0))
            .py(px(8.0))
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(pal.muted);
        match review.load_state() {
            ThreadsLoad::Idle => {}
            ThreadsLoad::Loading => status = status.child("Loading review threads…"),
            ThreadsLoad::Failed(error) => {
                let moved = matches!(error, ReviewThreadError::RevisionChanged(_));
                status = status
                    .child(
                        div()
                            .id("panel-diff-threads-error")
                            .a11y(
                                Role::Alert,
                                "panel.diff.threads.error",
                                format!("Could not load review threads: {error}"),
                            )
                            .text_color(pal.removed)
                            .child(format!("Could not load review threads: {error}")),
                    )
                    .child(thread_button(
                        "panel.diff.threads.retry".to_owned(),
                        if moved { "Reload diff" } else { "Retry" },
                        true,
                        pal,
                        cx.listener(move |panel, _, _, cx| {
                            if moved {
                                panel.reload(cx);
                            } else {
                                panel.load_review_threads(cx);
                            }
                        }),
                    ));
            }
            ThreadsLoad::Loaded(layout) => {
                if layout.truncated {
                    status = status.child("Only some of this pull request's threads were loaded.");
                }
                if !layout.unplaced.is_empty() {
                    let count = layout.unplaced.len();
                    status = status.child(
                        div()
                            .text_color(pal.ui_fg)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(if count == 1 {
                                "1 thread is not on a line of this diff".to_owned()
                            } else {
                                format!("{count} threads are not on a line of this diff")
                            }),
                    );
                }
            }
        }
        status.into_any_element()
    }

    /// The rows as short labels, for tests: `L h:r` unified line, `S h:l/r` split row
    /// (`-` for an empty side), `T id` placed thread, `U id` unplaced thread, `D id` inline
    /// draft, `status`. The review card has no label.
    #[doc(hidden)]
    #[must_use]
    pub fn review_rows_for_test(&self) -> Vec<String> {
        let layout = self.review.as_ref().and_then(ReviewThreadsState::layout);
        let side = |index: Option<usize>| index.map_or_else(|| "-".to_owned(), |i| i.to_string());
        self.rows
            .iter()
            .filter_map(|row| match *row {
                DiffRow::Line { hunk, line, .. } => Some(format!("L {hunk}:{line}")),
                DiffRow::Split {
                    hunk, left, right, ..
                } => Some(format!("S {hunk}:{}/{}", side(left), side(right))),
                DiffRow::Thread { slot, .. } => {
                    let layout = layout?;
                    Some(match slot {
                        ThreadSlot::Placed(index) => {
                            format!("T {}", layout.placed.get(index)?.thread.id)
                        }
                        ThreadSlot::Unplaced(index) => {
                            format!("U {}", layout.unplaced.get(index)?.thread.id)
                        }
                    })
                }
                DiffRow::ThreadsStatus { .. } => Some("status".to_owned()),
                DiffRow::Draft { id, .. } => Some(format!("D {id}")),
                _ => None,
            })
            .collect()
    }
}

fn side_label(side: PullRequestDiffSide) -> &'static str {
    match side {
        PullRequestDiffSide::Left => "old",
        PullRequestDiffSide::Right => "new",
    }
}

/// Where the thread is, as its own coordinates say; never a guessed diff row.
fn thread_location(thread: &PullRequestReviewThread) -> String {
    match thread.line {
        Some(line) => format!("{}:{line} ({})", thread.path, side_label(thread.side)),
        None => thread.path.clone(),
    }
}

fn thread_label(thread: &PullRequestReviewThread, unplaced: Option<&UnplacedReason>) -> String {
    let count = thread
        .comment_count
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(thread.comments.len());
    let state = if thread.is_resolved {
        "resolved"
    } else {
        "open"
    };
    let place = if unplaced.is_some() {
        format!(" on {}", thread_location(thread))
    } else {
        String::new()
    };
    format!("Review thread{place}, {state}, {count} comments")
}

fn thread_heading(
    thread: &PullRequestReviewThread,
    unplaced: Option<&UnplacedReason>,
    pal: &DiffPalette,
) -> AnyElement {
    let chip = |text: &'static str| {
        div()
            .px(px(6.0))
            .rounded(px(BUTTON_HEIGHT_PX / 2.0))
            .border_1()
            .border_color(pal.divider)
            .text_color(pal.muted)
            .child(text)
    };
    let mut heading = h_flex().w_full().gap(px(6.0)).text_color(pal.muted);
    if let Some(reason) = unplaced {
        heading = heading.child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().text_color(pal.ui_fg).child(thread_location(thread)))
                .child(reason.to_string()),
        );
    } else {
        heading = heading.child(div().flex_1().min_w_0());
    }
    heading
        .when(thread.is_outdated, |el| el.child(chip("Outdated")))
        .when(thread.is_resolved, |el| el.child(chip("Resolved")))
        .into_any_element()
}

pub(crate) fn thread_button(
    ax: String,
    label: &'static str,
    enabled: bool,
    pal: &DiffPalette,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    let hover_bg = pal.separator_bg;
    div()
        .id(ElementId::Name(SharedString::from(ax.clone())))
        .a11y_button(ax, label)
        .test_support()
        .flex_shrink_0()
        .h(px(BUTTON_HEIGHT_PX))
        .px(px(10.0))
        .flex()
        .items_center()
        .rounded(px(BUTTON_HEIGHT_PX / 2.0))
        .border_1()
        .border_color(pal.divider)
        .text_size(px(UI_TEXT_PX))
        .text_color(if enabled { pal.ui_fg } else { pal.muted })
        .child(label)
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(on_click)
        })
        .into_any_element()
}

#[cfg(test)]
#[path = "thread_rows_tests.rs"]
pub(crate) mod tests;
