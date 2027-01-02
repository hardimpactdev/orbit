//! The composer's side of new-thread drafts: what each draft holds, for the sidebar rows and
//! the drafts file, and how a discarded or restored draft goes in and out of the store.

use gpui_kit::App;

use super::super::composer_state::{ComposerDraft, queued_edit_key};
use super::{AttachmentUploadStatus, Composer, ComposerEvent, PendingAttachment};
use crate::drafts::{DraftAttachment, DraftContent};

/// The part of a draft that outlives the process: its text and its uploaded attachments.
fn saved_content(text: &str, attachments: &[PendingAttachment]) -> DraftContent {
    DraftContent {
        text: text.to_owned(),
        attachments: attachments
            .iter()
            .filter_map(|attachment| match &attachment.status {
                AttachmentUploadStatus::Ready(descriptor) => Some(DraftAttachment {
                    name: attachment.name.clone(),
                    size_bytes: attachment.size_bytes,
                    attachment: descriptor.clone(),
                    server: attachment.server.clone(),
                }),
                AttachmentUploadStatus::Uploading(_) | AttachmentUploadStatus::Error(_) => None,
            })
            .collect(),
    }
}

/// The name and size an uploaded attachment shows with in the composer.
fn attachment_name_and_size(attachment: &conn_contract::ChatAttachment) -> (String, usize) {
    let (name, size) = match attachment {
        conn_contract::ChatAttachment::Image(image) => (&image.name, image.size_bytes),
        conn_contract::ChatAttachment::File(file) => (&file.name, file.size_bytes),
        conn_contract::ChatAttachment::Unknown(other) => (&other.name, other.size_bytes),
    };
    (name.clone(), usize::try_from(size).unwrap_or(0))
}

/// `returned` with the `draft` typed since after it, a blank line between.
pub(super) fn before_draft(returned: String, draft: &str) -> String {
    if draft.trim().is_empty() {
        returned
    } else if returned.trim().is_empty() {
        draft.to_owned()
    } else {
        format!("{returned}\n\n{draft}")
    }
}

impl Composer {
    /// Calls `visit(key, text, attachments)` for every draft the composer holds: each parked one,
    /// then the live one under the active key. During a queued edit no draft is live, and its
    /// thread's is the one a switch would park now ([`Self::draft_after_unsaved_edit`]).
    fn each_draft(&self, cx: &App, mut visit: impl FnMut(&str, &str, &[PendingAttachment])) {
        let editing = self.editing_queued.as_ref();
        let edited_thread = editing.map(|editing| editing.thread_key.as_str());
        for (key, draft) in self.drafts.parked_drafts() {
            if Some(key) != edited_thread {
                visit(key, &draft.text, &draft.attachments);
            }
        }
        if let Some(editing) = editing {
            let draft = self.draft_after_unsaved_edit(editing, cx);
            visit(&editing.thread_key, &draft.text, &draft.attachments);
        } else if let Some(key) = self.drafts.active_key() {
            let text = self.textarea.read(cx).value();
            visit(key, &text, &self.attachments);
        }
    }

    /// Calls `visit(key, text, attachment count)` for every draft the composer holds.
    pub(crate) fn visit_drafts(&self, cx: &App, mut visit: impl FnMut(&str, &str, usize)) {
        self.each_draft(cx, |key, text, attachments| {
            visit(key, text, attachments.len());
        });
    }

    /// What every draft holds that outlives a restart, by store key.
    pub(crate) fn saved_drafts(&self, cx: &App) -> Vec<(String, DraftContent)> {
        let mut saved = Vec::new();
        self.each_draft(cx, |key, text, attachments| {
            saved.push((key.to_owned(), saved_content(text, attachments)));
        });
        saved
    }

    /// Puts a draft's text and attachments back under `key` (read from disk, or an undone
    /// discard). It shows when the composer next syncs to `key`.
    pub(crate) fn restore_draft(&mut self, key: &str, content: DraftContent) {
        let attachments = self.pending_attachments(content.attachments);
        self.drafts.park(
            key,
            ComposerDraft {
                text: content.text,
                attachments,
            },
        );
    }

    /// Replaces the live draft with its entry in `saved` (none empties it), without moving the
    /// keyboard: an update handover's outgoing app had the last word on it. That ends a queued
    /// edit, whose thread's draft is replaced.
    pub(crate) fn replace_live_draft(
        &mut self,
        saved: &std::collections::HashMap<String, DraftContent>,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<'_, Self>,
    ) {
        if let Some(editing) = self.editing_queued.take() {
            let _ = self
                .drafts
                .switch(Some(&editing.thread_key), ComposerDraft::default());
            cx.emit(ComposerEvent::CancelEditQueuedMessage);
        }
        let Some(key) = self.drafts.active_key() else {
            return;
        };
        let content = saved.get(key).cloned().unwrap_or_default();
        self.attachments = self.pending_attachments(content.attachments);
        self.textarea
            .update(cx, |input, cx| input.set_value(content.text, window, cx));
        self.on_draft_changed(cx);
        self.sync_inline_tokens(window, cx);
    }

    fn pending_attachments(&mut self, saved: Vec<DraftAttachment>) -> Vec<PendingAttachment> {
        saved
            .into_iter()
            .map(|saved| {
                let local_id = self.next_attachment_id;
                self.next_attachment_id = self.next_attachment_id.wrapping_add(1);
                PendingAttachment {
                    local_id,
                    name: saved.name,
                    size_bytes: saved.size_bytes,
                    status: AttachmentUploadStatus::Ready(saved.attachment),
                    source: None,
                    server: saved.server,
                }
            })
            .collect()
    }

    /// Puts a message whose send failed back under `key`: in the composer when `key` shows,
    /// else parked for that thread. `server` issued the attachments' ids. What the user typed or attached since stays, after the
    /// message, so a send that comes back never overwrites a draft.
    pub(crate) fn return_unsent(
        &mut self,
        key: &str,
        text: String,
        attachments: Vec<conn_contract::ChatAttachment>,
        server: Option<String>,
        window: Option<&mut gpui_kit::Window>,
        cx: &mut gpui_kit::Context<'_, Self>,
    ) {
        let mut returned: Vec<PendingAttachment> = attachments
            .into_iter()
            .map(|attachment| {
                let local_id = self.next_attachment_id;
                self.next_attachment_id = self.next_attachment_id.wrapping_add(1);
                let (name, size_bytes) = attachment_name_and_size(&attachment);
                PendingAttachment {
                    local_id,
                    name,
                    size_bytes,
                    status: AttachmentUploadStatus::Ready(attachment),
                    source: None,
                    server: server.clone(),
                }
            })
            .collect();
        if self.drafts.active_key() == Some(key) {
            let Some(window) = window else {
                return;
            };
            returned.append(&mut self.attachments);
            self.attachments = returned;
            let typed = self.textarea.read(cx).value().to_string();
            self.set_draft_text(before_draft(text, &typed), window, cx);
            return;
        }
        let parked = self.drafts.discard(key).unwrap_or_default();
        let text = before_draft(text, &parked.text);
        returned.extend(parked.attachments);
        self.drafts.park(
            key,
            ComposerDraft {
                text,
                attachments: returned,
            },
        );
        cx.notify();
    }

    /// Drops `key`'s draft once it is sent or discarded (`clearDraftThread`) and returns what
    /// it held, for an undo. The live draft clears on the next sync, and so does a queued edit in
    /// the draft's thread, which ends.
    pub(crate) fn discard_draft_key(
        &mut self,
        key: &str,
        cx: &mut gpui_kit::Context<'_, Self>,
    ) -> Option<DraftContent> {
        let edit = self
            .editing_queued
            .take_if(|editing| editing.thread_key == key);
        let live = if let Some(editing) = edit {
            let draft = self.draft_after_unsaved_edit(&editing, cx);
            let _ = self.drafts.discard(&queued_edit_key(&editing.run_id));
            cx.emit(ComposerEvent::CancelEditQueuedMessage);
            Some(saved_content(&draft.text, &draft.attachments))
        } else {
            (self.drafts.active_key() == Some(key)).then(|| {
                let text = self.textarea.read(cx).value().to_string();
                saved_content(&text, &self.attachments)
            })
        };
        let parked = self
            .drafts
            .discard(key)
            .map(|draft| saved_content(&draft.text, &draft.attachments));
        live.or(parked).filter(DraftContent::has_content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(local_id: u64, status: AttachmentUploadStatus) -> PendingAttachment {
        PendingAttachment {
            local_id,
            name: format!("file-{local_id}.txt"),
            size_bytes: 3,
            status,
            source: None,
            server: None,
        }
    }

    #[test]
    fn only_uploaded_attachments_outlive_the_process() {
        let ready: conn_contract::ChatAttachment = conn_contract::from_json(serde_json::json!({
            "type": "file",
            "id": "att-1",
            "name": "file-1.txt",
            "mimeType": "text/plain",
            "sizeBytes": 3,
        }))
        .expect("a file attachment");
        let content = saved_content(
            "text",
            &[
                pending(1, AttachmentUploadStatus::Ready(ready)),
                pending(2, AttachmentUploadStatus::Uploading(0.0)),
                pending(3, AttachmentUploadStatus::Error("offline".to_owned())),
            ],
        );
        assert_eq!(content.text, "text");
        let names: Vec<&str> = content
            .attachments
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, vec!["file-1.txt"]);
    }
}
