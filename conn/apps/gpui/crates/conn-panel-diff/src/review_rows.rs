//! New inline review comments and the review card of a pull request file inside the Diff
//! panel: the clickable line gutters, the draft rows, the summary field and the verdict
//! buttons.
//!
//! [`ReviewDrafts`] keeps the drafts and the submission in flight; this module starts drafts on
//! rows of the pinned diff and submissions on the shell's [`PullRequestReviewClient`], and hands
//! the outcomes back. An outcome for any submission but the one in flight is dropped, and the
//! threads refresh that follows an accepted review lands only on the same review state, so a
//! late answer never shows on another pull request or revision.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, ElementId, Entity, FontWeight, Role, SharedString, Window};
use gpui_kit::{div, px};

use conn_state::diff_parser::DiffFile;
use conn_state::review_coordinates::ReviewSide;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::CARD_RADIUS_PX;

use crate::review_submit::{
    InlineDraft, PullRequestKey, PullRequestReviewClient, ReviewDrafts, ReviewSubmitError,
    ReviewSubmitOutcome, ReviewVerdict,
};
use crate::review_threads::UnplacedReason;
use crate::thread_rows::thread_button;
use crate::{
    DiffLoadState, DiffPalette, DiffPanel, GutterComment, PullRequestDiffSource, ReviewRowExtras,
    UI_LINE_HEIGHT_PX, UI_TEXT_PX,
};

impl DiffPanel {
    /// Lets the pull request file submit reviews through `client`; `None` keeps drafting but
    /// refuses to submit. The shell sets it after it opens the file.
    pub fn set_pull_request_review_client(
        &mut self,
        client: Option<PullRequestReviewClient>,
        cx: &mut Context<'_, Self>,
    ) {
        self.review_client = client;
        cx.notify();
    }

    /// The pending review of the pull request on show.
    #[must_use]
    pub fn pull_request_review(&self) -> Option<&ReviewDrafts> {
        let source = self.pull_request_source()?;
        self.review_drafts.get(&PullRequestKey::of(source))
    }

    /// The pending review of `key`, shown or not.
    #[must_use]
    pub fn pull_request_review_of(&self, key: &PullRequestKey) -> Option<&ReviewDrafts> {
        self.review_drafts.get(key)
    }

    /// The pinned source and loaded file of the pull request on show, when it shows with review
    /// threads (and so with a revision fence).
    fn shown_review_file(&self) -> Option<(&PullRequestDiffSource, &DiffFile)> {
        self.review.as_ref()?;
        let source = self.pull_request_source()?;
        let DiffLoadState::Loaded(files) = &self.state else {
            return None;
        };
        Some((source, files.first()?))
    }

    /// [`Self::shown_review_file`], owned, for an action that also changes the panel.
    fn shown_review_file_owned(&self) -> Option<(PullRequestDiffSource, DiffFile)> {
        self.shown_review_file()
            .map(|(source, file)| (source.clone(), file.clone()))
    }

    /// Whether lines of the shown file take new comments: it shows with review threads, read
    /// with a provider account. Checked for every drawn line, so it copies nothing.
    fn can_draft_review(&self) -> bool {
        self.shown_review_file().is_some_and(|(source, file)| {
            !file.is_binary
                && source
                    .expected_account_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
        })
    }

    pub(crate) fn review_row_extras(&self) -> ReviewRowExtras {
        let card = self.review.is_some() && self.pull_request.is_some();
        let drafts = self
            .shown_review_file()
            .and_then(|(source, file)| {
                self.review_drafts
                    .get(&PullRequestKey::of(source))
                    .map(|drafts| drafts.anchored(source, file))
            })
            .unwrap_or_default();
        ReviewRowExtras { drafts, card }
    }

    /// Checks the shown pull request's drafts against the file that just loaded.
    pub(crate) fn revalidate_review_drafts(&mut self) {
        let Some((source, file)) = self.shown_review_file_owned() else {
            return;
        };
        if let Some(drafts) = self.review_drafts.get_mut(&PullRequestKey::of(&source)) {
            drafts.revalidate(&source, &file);
        }
        self.rebuild_rows();
    }

    /// Forgets the draft and summary fields; their text stays in `review_drafts`.
    pub(crate) fn clear_review_inputs(&mut self) {
        self.draft_inputs.clear();
        self.summary_input = None;
        self.draft_inputs_key = None;
        self.focus_draft = None;
    }

    /// The click on a line-number gutter that starts a draft on that line, when the line may
    /// take one.
    pub(crate) fn gutter_comment(
        &self,
        file: usize,
        hunk: usize,
        row: usize,
        side: ReviewSide,
        cx: &mut Context<'_, Self>,
    ) -> Option<GutterComment> {
        if file != 0 || !self.can_draft_review() {
            return None;
        }
        let side_name = match side {
            ReviewSide::Left => "left",
            ReviewSide::Right => "right",
        };
        Some(GutterComment {
            ax: format!("panel.diff.comment.{hunk}.{row}.{side_name}"),
            label: "Comment on this line".to_owned(),
            on_click: Box::new(cx.listener(move |panel, _, _, cx| {
                // A line that cannot take a comment offers no gutter; nothing to show here.
                let _ = panel.add_review_draft(hunk, row, side, cx);
            })),
        })
    }

    /// Starts a new inline comment on row `row` of hunk `hunk` of the shown file, on `side`,
    /// and returns its draft ID. A draft already on that line comes back instead.
    ///
    /// # Errors
    ///
    /// Refuses while no pull request file shows with review threads, and a row that is not
    /// exactly one line of the pinned diff on that side.
    pub fn add_review_draft(
        &mut self,
        hunk: usize,
        row: usize,
        side: ReviewSide,
        cx: &mut Context<'_, Self>,
    ) -> Result<u64, UnplacedReason> {
        let (source, file) = self
            .shown_review_file_owned()
            .ok_or(UnplacedReason::LineNotInDiff)?;
        let key = PullRequestKey::of(&source);
        let id = self
            .review_drafts
            .entry(key.clone())
            .or_insert_with(|| ReviewDrafts::new(key))
            .add(&source, &file, hunk, row, side)?;
        self.focus_draft = Some(id);
        self.rebuild_rows_keeping_scroll();
        cx.notify();
        Ok(id)
    }

    /// Replaces a draft's text. Its field shows it on the next render.
    pub fn set_review_draft_body(
        &mut self,
        id: u64,
        text: impl Into<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(drafts) = self.shown_review_drafts_mut()
            && drafts.in_flight().is_none()
            && drafts.set_body(id, text.into())
        {
            self.draft_inputs.remove(&id);
            cx.notify();
        }
    }

    /// Drops a draft of the shown pull request. Nothing changes while a review is submitting.
    pub fn discard_review_draft(&mut self, id: u64, cx: &mut Context<'_, Self>) {
        if let Some(drafts) = self.shown_review_drafts_mut()
            && drafts.in_flight().is_none()
            && drafts.discard(id)
        {
            self.draft_inputs.remove(&id);
            self.rebuild_rows_keeping_scroll();
            cx.notify();
        }
    }

    /// Replaces the review summary. Its field shows it on the next render.
    pub fn set_review_summary(&mut self, text: impl Into<String>, cx: &mut Context<'_, Self>) {
        let Some(source) = self.pull_request_source().cloned() else {
            return;
        };
        let key = PullRequestKey::of(&source);
        self.review_drafts
            .entry(key.clone())
            .or_insert_with(|| ReviewDrafts::new(key))
            .set_summary(text.into());
        self.summary_input = None;
        cx.notify();
    }

    fn shown_review_drafts_mut(&mut self) -> Option<&mut ReviewDrafts> {
        let key = PullRequestKey::of(self.pull_request_source()?);
        self.review_drafts.get_mut(&key)
    }

    /// Submits the shown pull request's drafts and summary with `verdict`, then refreshes its
    /// threads. Every draft stays until Hub accepts the review; a refusal or failure keeps them
    /// all and shows why on the review card.
    ///
    /// # Errors
    ///
    /// Refuses before anything is sent while a submission is in flight, without a provider
    /// account or Orbit client, while a draft is detached, blank or bound to another revision,
    /// a request for changes without a summary, and an empty comment review.
    pub fn submit_pull_request_review(
        &mut self,
        verdict: ReviewVerdict,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), ReviewSubmitError> {
        let view = self.pull_request.clone().ok_or(ReviewSubmitError::Stale)?;
        let source = view.source.clone();
        let key = PullRequestKey::of(&source);
        let drafts = self
            .review_drafts
            .entry(key.clone())
            .or_insert_with(|| ReviewDrafts::new(key));
        let submission = drafts.begin_submit(&source, verdict);
        self.rebuild_rows_keeping_scroll();
        cx.notify();
        let submission = submission?;
        let (Some(threads), Some(client)) = (view.threads, self.review_client.clone()) else {
            if let Some(drafts) = self.review_drafts.get_mut(&submission.key) {
                drafts.abandon(&submission, ReviewSubmitError::Unavailable);
            }
            return Err(ReviewSubmitError::Unavailable);
        };
        let file = match &self.state {
            DiffLoadState::Loaded(files) => files.first().cloned(),
            _ => None,
        };
        let epoch = self.review_epoch;
        let ticket = self.review.as_ref().map(crate::ReviewThreadsState::ticket);
        cx.spawn(async move |this, cx| {
            let outcome = client
                .submit(&threads, &source, file.as_ref(), &submission)
                .await;
            let _ = this.update(cx, |panel, cx| {
                let refreshed = match &outcome {
                    ReviewSubmitOutcome::Submitted { refreshed } => refreshed.clone(),
                    ReviewSubmitOutcome::Refused(_) => None,
                };
                let applied = panel
                    .review_drafts
                    .get_mut(&submission.key)
                    .is_some_and(|drafts| drafts.finish(&submission, outcome));
                if !applied {
                    return;
                }
                // The refresh shows only on the review state it was read for.
                if let (Some(ticket), Some(result)) = (ticket, refreshed)
                    && panel.review_is_current(epoch, &source)
                    && let Some(review) = panel.review.as_mut()
                    && review.finish_load(ticket, result)
                {
                    panel.sync_reply_inputs(cx);
                }
                panel.sync_review_inputs(cx);
                panel.rebuild_rows_keeping_scroll();
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    /// Drops the fields of drafts an accepted review removed, and the summary field once its
    /// text was sent.
    fn sync_review_inputs(&mut self, cx: &Context<'_, Self>) {
        let Some(drafts) = self.pull_request_review() else {
            self.clear_review_inputs();
            return;
        };
        let live: Vec<u64> = drafts.drafts().iter().map(|draft| draft.id).collect();
        let summary_empty = drafts.summary().is_empty();
        self.draft_inputs.retain(|id, _| live.contains(id));
        if summary_empty
            && self
                .summary_input
                .as_ref()
                .is_some_and(|(input, _)| !input.read(cx).value().is_empty())
        {
            self.summary_input = None;
        }
    }

    /// Binds the fields to the shown pull request, dropping those of another one.
    fn bind_review_inputs(&mut self) -> Option<PullRequestKey> {
        let key = PullRequestKey::of(self.pull_request_source()?);
        if self.draft_inputs_key.as_ref() != Some(&key) {
            self.clear_review_inputs();
            self.draft_inputs_key = Some(key.clone());
        }
        Some(key)
    }

    fn draft_input(
        &mut self,
        draft: &InlineDraft,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<InputState>> {
        self.bind_review_inputs()?;
        let id = draft.id;
        if let Some((input, _)) = self.draft_inputs.get(&id) {
            return Some(input.clone());
        }
        let body = draft.body.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Comment on this line…")
                .default_value(body)
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |panel, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let text = input.read(cx).value().to_string();
                    if let Some(drafts) = panel.shown_review_drafts_mut()
                        && drafts.in_flight().is_none()
                    {
                        drafts.set_body(id, text);
                    }
                    cx.notify();
                }
            },
        );
        if self.focus_draft == Some(id) {
            self.focus_draft = None;
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        self.draft_inputs.insert(id, (input.clone(), subscription));
        Some(input)
    }

    fn summary_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<InputState>> {
        self.bind_review_inputs()?;
        if let Some((input, _)) = &self.summary_input {
            return Some(input.clone());
        }
        let summary = self
            .pull_request_review()
            .map(|drafts| drafts.summary().to_owned())
            .unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Summary (optional when approving)")
                .default_value(summary)
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |panel, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let text = input.read(cx).value().to_string();
                    if let Some(source) = panel.pull_request_source().cloned() {
                        let key = PullRequestKey::of(&source);
                        panel
                            .review_drafts
                            .entry(key.clone())
                            .or_insert_with(|| ReviewDrafts::new(key))
                            .set_summary(text);
                    }
                    cx.notify();
                }
            },
        );
        self.summary_input = Some((input.clone(), subscription));
        Some(input)
    }

    /// One pending inline comment under its row: its place, text field and Discard.
    pub(crate) fn render_draft_row(
        &mut self,
        id: u64,
        pal: &DiffPalette,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(drafts) = self.pull_request_review() else {
            return div().into_any_element();
        };
        let Some(draft) = drafts.draft(id).cloned() else {
            return div().into_any_element();
        };
        let submitting = drafts.in_flight().is_some();
        let ax = format!("panel.diff.draft.{id}");
        let mut card = draft_card(&ax, &draft, pal).child(
            div()
                .text_color(pal.muted)
                .child(format!("Pending comment on {}", draft.location())),
        );
        card = if submitting {
            card.child(div().w_full().child(draft.body.clone()))
        } else if let Some(input) = self.draft_input(&draft, window, cx) {
            card.child(field(&format!("{ax}.body"), "Comment", &input, pal))
        } else {
            card
        };
        card = card.child(h_flex().w_full().justify_end().child(thread_button(
            format!("{ax}.discard"),
            "Discard",
            !submitting,
            pal,
            cx.listener(move |panel, _, _, cx| panel.discard_review_draft(id, cx)),
        )));
        div()
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .child(card)
            .into_any_element()
    }

    /// The pending review: drafts not on a row of this view, the summary field, the outcome of
    /// the last submission and the verdict buttons.
    pub(crate) fn render_review_card(
        &mut self,
        pal: &DiffPalette,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(source) = self.pull_request_source().cloned() else {
            return div().into_any_element();
        };
        // The drafts on rows of this view, as the rows were last built.
        let anchored: Vec<u64> = self
            .rows
            .iter()
            .filter_map(|row| match row {
                crate::DiffRow::Draft { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        let drafts = self.pull_request_review();
        let all: Vec<InlineDraft> = drafts.map(|d| d.drafts().to_vec()).unwrap_or_default();
        let in_flight = drafts.and_then(ReviewDrafts::in_flight);
        let error = drafts.and_then(ReviewDrafts::error).cloned();
        let submitted = drafts.and_then(ReviewDrafts::submitted);
        let can_write = source
            .expected_account_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty());
        let connected = self.review_client.is_some();

        let count = all.len();
        let mut card = v_flex()
            .id("panel-diff-review")
            .a11y_group("panel.diff.review", "Review")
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
            .child(
                h_flex()
                    .w_full()
                    .gap(px(6.0))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Review"))
                    .child(div().text_color(pal.muted).child(match count {
                        0 => "No pending comments".to_owned(),
                        1 => "1 pending comment".to_owned(),
                        n => format!("{n} pending comments"),
                    })),
            );

        // Drafts with no row here: detached ones, and those on other files of the pull
        // request. Their text is always shown so nothing is lost.
        for draft in all.iter().filter(|draft| !anchored.contains(&draft.id)) {
            let ax = format!("panel.diff.review.draft.{}", draft.id);
            let reason = draft.detached.map_or_else(
                || "On another file of this pull request.".to_owned(),
                |detached| detached.to_string(),
            );
            let id = draft.id;
            card = card.child(
                draft_card(&ax, draft, pal)
                    .child(div().text_color(pal.ui_fg).child(draft.location()))
                    .child(
                        div()
                            .text_color(if draft.detached.is_some() {
                                pal.removed
                            } else {
                                pal.muted
                            })
                            .child(reason),
                    )
                    .child(div().w_full().child(if draft.body.is_empty() {
                        "(empty)".to_owned()
                    } else {
                        draft.body.clone()
                    }))
                    .child(h_flex().w_full().justify_end().child(thread_button(
                        format!("{ax}.discard"),
                        "Discard",
                        in_flight.is_none(),
                        pal,
                        cx.listener(move |panel, _, _, cx| panel.discard_review_draft(id, cx)),
                    ))),
            );
        }

        if !can_write {
            return wrap(
                card.child(
                    div()
                        .text_color(pal.muted)
                        .child("Read without a provider account, so reviews are off."),
                ),
            );
        }

        if in_flight.is_some() {
            let summary = self
                .pull_request_review()
                .map(|d| d.summary().to_owned())
                .unwrap_or_default();
            if !summary.is_empty() {
                card = card.child(div().w_full().text_color(pal.muted).child(summary));
            }
        } else if let Some(input) = self.summary_input(window, cx) {
            card = card.child(field("panel.diff.review.summary", "Summary", &input, pal));
        }

        if let Some(error) = &error {
            card = card.child(
                div()
                    .id("panel-diff-review-error")
                    .a11y(Role::Alert, "panel.diff.review.error", error.to_string())
                    .test_support()
                    .text_color(pal.removed)
                    .child(error.to_string()),
            );
        } else if let Some(verdict) = submitted {
            card = card.child(
                div()
                    .id("panel-diff-review-done")
                    .a11y(Role::Status, "panel.diff.review.done", verdict.done())
                    .test_support()
                    .text_color(pal.added)
                    .child(verdict.done()),
            );
        }
        if !connected {
            card = card.child(
                div()
                    .text_color(pal.muted)
                    .child(ReviewSubmitError::Unavailable.to_string()),
            );
        }

        let mut buttons = h_flex().w_full().gap(px(6.0)).justify_end();
        if matches!(error, Some(ReviewSubmitError::RevisionChanged(_))) {
            buttons = buttons.child(thread_button(
                "panel.diff.review.reload".to_owned(),
                "Reload diff",
                true,
                pal,
                cx.listener(|panel, _, _, cx| panel.reload(cx)),
            ));
        }
        for verdict in ReviewVerdict::ALL {
            let label = if in_flight == Some(verdict) {
                "Submitting…"
            } else {
                verdict.label()
            };
            buttons = buttons.child(thread_button(
                format!("panel.diff.review.{}", verdict.as_hub()),
                label,
                in_flight.is_none() && connected,
                pal,
                cx.listener(move |panel, _, _, cx| {
                    // A refusal is recorded on the review card and shown there.
                    let _ = panel.submit_pull_request_review(verdict, cx);
                }),
            ));
        }
        wrap(card.child(buttons))
    }

    /// Whether the shown file offers a gutter comment on `(hunk, row)` on `side`, for tests.
    #[doc(hidden)]
    #[must_use]
    pub fn review_line_commentable_for_test(
        &self,
        hunk: usize,
        row: usize,
        side: ReviewSide,
    ) -> bool {
        let Some((source, file)) = self.shown_review_file() else {
            return false;
        };
        if !self.can_draft_review() {
            return false;
        }
        let mut probe = ReviewDrafts::new(PullRequestKey::of(source));
        probe.add(source, file, hunk, row, side).is_ok()
    }
}

fn draft_card(
    ax: &str,
    draft: &InlineDraft,
    pal: &DiffPalette,
) -> impl ParentElement + IntoElement + 'static {
    v_flex()
        .id(ElementId::Name(SharedString::from(ax.to_owned())))
        .a11y_group(
            ax.to_owned(),
            format!("Pending comment on {}", draft.location()),
        )
        .test_support()
        .w_full()
        .gap(px(6.0))
        .p(px(8.0))
        .rounded(px(CARD_RADIUS_PX))
        .border_1()
        .border_color(if draft.detached.is_some() {
            pal.removed
        } else {
            pal.divider
        })
        .bg(pal.card_bg)
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(pal.ui_fg)
}

fn field(ax: &str, label: &str, input: &Entity<InputState>, pal: &DiffPalette) -> AnyElement {
    div()
        .id(ElementId::Name(SharedString::from(ax.to_owned())))
        .a11y_group(ax.to_owned(), label.to_owned())
        .w_full()
        .rounded(px(6.0))
        .border_1()
        .border_color(pal.divider)
        .px(px(8.0))
        .py(px(2.0))
        .child(
            Input::new(input)
                .appearance(false)
                .text_size(px(UI_TEXT_PX)),
        )
        .into_any_element()
}

fn wrap(card: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .px(px(12.0))
        .py(px(6.0))
        .child(card)
        .into_any_element()
}

#[cfg(test)]
#[path = "review_rows_tests.rs"]
mod tests;
