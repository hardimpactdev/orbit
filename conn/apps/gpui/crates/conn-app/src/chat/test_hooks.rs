//! Test-only accessors and helpers for [`ChatView`].

use std::rc::Rc;

use gpui_kit::{Context, Entity};

use super::composer::Composer;
use super::{ChatView, PendingSendRow, image_store, thread_links};

impl ChatView {
    /// Test helper: keeps attachment bytes in `store` from now on.
    pub(crate) fn set_image_store_for_test(&mut self, store: image_store::ImageStore) {
        self.image_store = store;
    }

    /// Test helper: drops every decoded thumbnail, as a restart does.
    pub(crate) fn drop_thumbs_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.cancel_thumb_loads(cx);
        for image in self.attachment_thumbs.get_mut().clear() {
            image.release(cx);
        }
    }

    /// Test helper: the environment the chat keys attachments by.
    pub(crate) fn environment_key_for_test(&self) -> Option<String> {
        self.environment_key.clone()
    }

    /// Test helper: gallery tiles that painted a picture in the last render.
    pub(crate) fn ready_tiles_for_test(&self) -> usize {
        self.ready_tiles.get()
    }

    /// Test helper: the question and secret cards that keep their state (and drafts).
    pub(crate) fn pending_card_ids_for_test(&self) -> Vec<String> {
        self.pending_card_ids.clone()
    }

    /// Test helper: the goal strip above the composer, if shown.
    pub(crate) fn goal_banner_for_test(&self) -> Option<super::GoalBanner> {
        self.goal.banner().cloned()
    }

    /// Test helper: whether the goal tray's last render asked its glyph to turn.
    pub(crate) fn goal_glyph_turning_for_test(&self) -> bool {
        self.goal_glyph_turning.get()
    }

    /// The neutral notice above the composer (`set_notice`), as shown on the open thread.
    pub(crate) fn notice_for_test(&self) -> Option<&str> {
        self.visible_notice()
    }

    /// Returns the active error banner text for headless GPUI tests.
    #[must_use]
    pub(crate) fn error_for_test(&self) -> Option<String> {
        self.error_banner.clone()
    }

    /// The banners of requests that did not start, oldest first.
    #[must_use]
    pub(crate) fn unstarted_prompts_for_test(&self) -> Vec<super::UnstartedPrompt> {
        self.unstarted_prompts.clone()
    }

    /// Whether a left press armed the transcript's selection drag (and its edge auto-scroll).
    pub(crate) fn selection_drag_active_for_test(&self) -> bool {
        self.selection_drag_active
    }

    /// The speed the selection's edge auto-scroll runs at, in pixels per tick, when it runs.
    pub(crate) fn selection_autoscroll_delta_for_test(&self) -> Option<f32> {
        self.selection_autoscroll_delta
    }

    /// Scrolls the timeline by `delta` pixels (negative scrolls up, toward older messages).
    pub(crate) fn scroll_timeline_by_for_test(&mut self, delta: f32, cx: &mut Context<'_, Self>) {
        self.viewport.scroll_by_for_test(gpui_kit::px(delta));
        cx.notify();
    }

    /// Current logical scroll top of the timeline list.
    pub(crate) fn scroll_top_for_test(&self) -> gpui_kit::ListOffset {
        self.viewport.list().logical_scroll_top()
    }

    /// Directly positions the timeline list (for deterministic anchor/prefetch tests).
    pub(crate) fn set_scroll_top_for_test(
        &mut self,
        offset: gpui_kit::ListOffset,
        cx: &mut Context<'_, Self>,
    ) {
        self.viewport
            .queue_nav(super::viewport::PendingNav::RawOffset(offset));
        cx.notify();
    }

    /// Measured window bounds of the virtual item owning `entry_id`, if painted.
    pub(crate) fn entry_bounds_for_test(
        &self,
        entry_id: &str,
    ) -> Option<gpui_kit::Bounds<gpui_kit::Pixels>> {
        let ix = self
            .viewport
            .committed()
            .iter()
            .position(|stamp| stamp.owns_entry(entry_id))?;
        self.viewport.list().bounds_for_item(ix)
    }

    /// The timeline's scroll offset: zero at the top of its content, more negative further down.
    pub(crate) fn timeline_scroll_for_test(&self) -> gpui_kit::Point<gpui_kit::Pixels> {
        self.viewport.list().scroll_px_offset_for_scrollbar()
    }

    /// The layout the thread was last given and the lane width its rows were measured at.
    pub(crate) fn width_for_test(&self) -> (super::ChatWidth, f32) {
        (self.width, self.sent_lane_px)
    }

    /// The prompt the reader jumped to last (`show_prompt`), until the thread moves on.
    pub(crate) fn anchored_prompt_for_test(&self) -> Option<String> {
        self.anchored_prompt.clone()
    }

    /// Loads a queued message into the composer, as its Edit does. The open queue can lie over the
    /// controls of a request, so a test of what they do acts without the pointer.
    pub(crate) fn edit_queued_run_for_test(
        &mut self,
        run_id: &str,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.edit_queued_run(run_id, window, cx);
    }

    /// Accept on the panel of the approval of entry `entry_id`, as a press on it.
    pub(crate) fn accept_approval_for_test(&mut self, entry_id: &str, cx: &mut Context<'_, Self>) {
        self.answer_own_approval(entry_id, "accept", cx);
    }

    /// The Send of the panel of the question of entry `entry_id`, as a press on it.
    pub(crate) fn send_answer_for_test(
        &mut self,
        entry_id: &str,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.answer_question_from_panel(entry_id, true, window, cx);
    }

    /// Returns the child composer entity for headless GPUI tests.
    pub(crate) fn composer_for_test(&self) -> Entity<Composer> {
        self.composer.clone()
    }

    /// The timeline rows drawn (excluding `EndSpacer`): with any, the view draws them, never the loader.
    pub(crate) fn timeline_rows_for_test(&self) -> usize {
        self.cache
            .items()
            .iter()
            .filter(|item| !matches!(item, super::cache::VirtualItem::EndSpacer))
            .count()
    }

    pub(crate) fn pending_sends_for_test(&self) -> Vec<PendingSendRow> {
        self.pending_sends.clone()
    }

    pub(crate) fn thread_directory_for_test(&self) -> Option<Rc<thread_links::ThreadDirectory>> {
        self.thread_directory.clone()
    }

    /// The driver the subagent card `id` shows its child running, as the last chat sync set it.
    pub(crate) fn subagent_driver_for_test(&self, id: &str) -> Option<String> {
        self.subagent_children.get(id)?.driver.clone()
    }

    /// Whether pending question card `entry_id` is currently locked awaiting confirmation.
    pub(crate) fn user_input_responding_for_test(&self, entry_id: &str) -> Option<bool> {
        self.user_input_cards
            .get(entry_id)
            .map(|state| state.responding)
    }

    /// The error shown on pending question card `entry_id`, if any.
    pub(crate) fn user_input_error_for_test(&self, entry_id: &str) -> Option<String> {
        self.user_input_cards
            .get(entry_id)
            .and_then(|state| state.error.clone())
    }

    /// Triggers Skip (`thread.user-input.dismiss`) on pending question card `entry_id`.
    pub(crate) fn dismiss_user_input_for_test(
        &mut self,
        entry_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.dismiss_user_input(entry_id, cx);
    }

    /// Submits a synthetic text answer to the active pending question card.
    pub(crate) fn answer_pending_question_for_test(
        &mut self,
        text: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.answer_pending_question(text, cx);
    }
}

mod code_copy_tests {
    use gpui_kit::TestAppContext;
    use std::time::Duration;

    #[gpui_kit::test]
    fn copying_code_restarts_only_that_blocks_feedback(cx: &mut TestAppContext) {
        let (_, app) = crate::ui_tests::mount_app(cx);
        let chat = app.read_with(cx, |app, _| app.chat_for_test());
        let copy = |cx: &mut TestAppContext, key: &str| {
            chat.update(cx, |chat, cx| chat.mark_code_copied(key.to_owned(), cx));
            cx.run_until_parked();
        };
        let copied = |cx: &mut TestAppContext, key: &str| {
            chat.read_with(cx, |chat, _| chat.copied_code_blocks.contains_key(key))
        };
        let advance = |cx: &mut TestAppContext, ms| {
            cx.executor().advance_clock(Duration::from_millis(ms));
            cx.run_until_parked();
        };
        copy(cx, "a");
        copy(cx, "b");
        advance(cx, 900);
        copy(cx, "a");
        advance(cx, 300);
        assert!(copied(cx, "a"));
        assert!(!copied(cx, "b"));
        advance(cx, 899);
        assert!(copied(cx, "a"));
        advance(cx, 1);
        assert!(!copied(cx, "a"));
    }
}
