//! Test-only helpers and accessors for [`Composer`].

use std::sync::Arc;

use conn_contract::ChatAttachment;
use gpui_kit::{App, Context, Window};

use super::super::attachment_thumb;
use super::{AttachmentUploadStatus, Composer, PendingAttachment};

impl Composer {
    /// Test helper: the composer after a plan finished in Plan mode, with permissions other than
    /// the default and context usage reported, and an empty prompt: it offers Implement.
    pub(crate) fn show_finished_plan_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.interaction_mode = "plan".to_owned();
        self.runtime_mode = "full-access".to_owned();
        self.default_runtime_mode = "auto-accept-edits".to_owned();
        self.plan_follow_up = Some("# Plan\n\n- Narrow the thread".to_owned());
        self.show_context_usage_for_test(cx);
    }

    /// Test helper: the thread runs with the default permissions (no permissions chip) and
    /// reports its context usage, so the footer shows the meter beside the model picker.
    pub(crate) fn show_default_permissions_and_usage_for_test(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) {
        self.default_runtime_mode.clone_from(&self.runtime_mode);
        self.show_context_usage_for_test(cx);
    }

    /// Test helper: the thread reports its context usage, so the footer shows the meter.
    pub(crate) fn show_context_usage_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.context_window = Some(super::ContextWindowSnapshot {
            used_tokens: 42_000.0,
            max_tokens: Some(200_000.0),
            cost: Some((0.42, "USD".to_owned())),
            ..super::ContextWindowSnapshot::default()
        });
        cx.notify();
    }

    #[must_use]
    pub(crate) fn draft_text_for_test(&self, cx: &App) -> String {
        self.textarea.read(cx).value().to_string()
    }

    /// How many inline tokens (chips) the composer textarea holds.
    #[must_use]
    pub(crate) fn inline_token_count_for_test(&self, cx: &App) -> usize {
        self.textarea.read(cx).tokens().len()
    }

    /// Whether a render would still schedule a token catch-up for a context change.
    #[must_use]
    pub(crate) fn token_context_dirty_for_test(&self) -> bool {
        self.token_context_dirty
    }

    pub(crate) fn parked_text_for_test(&self, key: &str) -> Option<String> {
        self.drafts.parked_draft(key).map(|d| d.text.clone())
    }

    pub(crate) fn attachment_states_for_test(&self) -> Vec<(String, String)> {
        Self::states_for_test(&self.attachments)
    }

    pub(crate) fn parked_attachment_states_for_test(&self, key: &str) -> Vec<(String, String)> {
        self.drafts
            .parked_draft(key)
            .map(|d| Self::states_for_test(&d.attachments))
            .unwrap_or_default()
    }

    fn states_for_test(attachments: &[PendingAttachment]) -> Vec<(String, String)> {
        attachments
            .iter()
            .map(|a| {
                let state = match &a.status {
                    AttachmentUploadStatus::Uploading(_) => "uploading".to_owned(),
                    AttachmentUploadStatus::Ready(att) => {
                        let id = match att {
                            ChatAttachment::Image(img) => img.id.as_str(),
                            ChatAttachment::File(file) => file.id.as_str(),
                            ChatAttachment::Unknown(_) => "unknown",
                        };
                        format!("ready:{id}")
                    }
                    AttachmentUploadStatus::Error(err) => format!("error:{err}"),
                };
                (a.name.clone(), state)
            })
            .collect()
    }

    /// Test helper: stages an image as a paste does, without uploading it. Returns its id.
    pub(crate) fn stage_image_for_test(
        &mut self,
        name: &str,
        mime_type: &str,
        bytes: Vec<u8>,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) -> u64 {
        let local_id = self.next_attachment_id;
        self.next_attachment_id = self.next_attachment_id.wrapping_add(1);
        self.decode_attachment_preview(local_id, mime_type, &bytes, window, cx);
        self.attachments.push(PendingAttachment {
            local_id,
            name: name.to_owned(),
            size_bytes: bytes.len(),
            status: AttachmentUploadStatus::Uploading(0.0),
            source: None,
            server: self.server.clone(),
        });
        cx.notify();
        local_id
    }

    /// Test helper: stages an image and uploads it, as a paste does. Returns its id.
    pub(crate) fn upload_image_for_test(
        &mut self,
        name: &str,
        mime_type: &str,
        bytes: Vec<u8>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> u64 {
        let local_id = self.next_attachment_id;
        self.stage_and_upload_bytes(name.to_owned(), mime_type.to_owned(), bytes, window, cx);
        local_id
    }

    /// Test helper: the chip's remove button.
    pub(crate) fn remove_attachment_for_test(&mut self, local_id: u64, cx: &mut Context<'_, Self>) {
        self.remove_attachment(local_id, cx);
    }

    /// Test helper: the decoded thumbnail of staged image `local_id`, once it is ready.
    pub(crate) fn attachment_preview_image_for_test(
        &self,
        local_id: u64,
    ) -> Option<Arc<gpui_kit::RenderImage>> {
        match self.attachment_previews.get(&local_id)? {
            attachment_thumb::SentImage::Ready(image) => Some(image.clone()),
            _ => None,
        }
    }

    /// Test helper: how many staged-image thumbnails the composer holds, and how many decoded.
    pub(crate) fn attachment_previews_for_test(&self) -> (usize, usize) {
        let ready = self
            .attachment_previews
            .values()
            .filter(|p| matches!(p, attachment_thumb::SentImage::Ready(_)))
            .count();
        (self.attachment_previews.len(), ready)
    }

    /// The textarea's selection, as UTF-8 byte offsets.
    #[must_use]
    pub(crate) fn selected_range_for_test(&self, cx: &App) -> std::ops::Range<usize> {
        self.textarea.read(cx).selected_range()
    }

    /// The prompt's own editor, for a test that types through the input method.
    pub(crate) fn textarea_for_test(&self) -> gpui_kit::Entity<super::TextareaState> {
        self.textarea.clone()
    }

    /// Where the textarea laid out its text (scrolled origin) and its visible box, last frame.
    #[must_use]
    pub(crate) fn textarea_bounds_for_test(
        &self,
        cx: &App,
    ) -> (
        Option<gpui_kit::Bounds<gpui_kit::Pixels>>,
        gpui_kit::Bounds<gpui_kit::Pixels>,
    ) {
        let input = self.textarea.read(cx);
        (input.text_bounds(), input.input_bounds())
    }

    /// Replaces the draft text as a restore does, with the caret at the end.
    pub(crate) fn set_text_for_test(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.textarea
            .update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
    }
}
