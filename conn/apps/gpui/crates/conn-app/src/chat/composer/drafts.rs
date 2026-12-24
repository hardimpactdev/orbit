//! The composer's side of new-thread drafts: what each draft holds, for the sidebar rows and
//! the drafts file, and how a discarded or restored draft goes in and out of the store.

use gpui_kit::App;

use super::super::composer_state::{ComposerDraft, draft_id_from_key};
use super::{AttachmentUploadStatus, Composer, PendingAttachment};
use crate::drafts::{DraftAttachment, DraftContent};

/// Orbit uploads use server IDs. A direct connection can use a URL instead.
/// Never store a credential-bearing URL or collapse it onto another endpoint.
fn saved_upload_owner(server: &str) -> Option<String> {
    if server.contains("://") {
        let url = url::Url::parse(server).ok()?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
    }
    Some(server.to_owned())
}

/// A new-thread draft can be between machines. Keep unfinished files by name
/// until the new server supplies a descriptor. Never persist local bytes.
fn saved_content(key: &str, text: &str, attachments: &[PendingAttachment]) -> DraftContent {
    let new_thread = draft_id_from_key(key).is_some();
    DraftContent {
        text: text.to_owned(),
        attachments: attachments
            .iter()
            .filter_map(|file| {
                let attachment = match &file.status {
                    AttachmentUploadStatus::Ready(descriptor) => Some(descriptor.clone()),
                    _ if new_thread => None,
                    _ => return None,
                };
                Some(DraftAttachment {
                    name: file.name.clone(),
                    size_bytes: file.size_bytes,
                    server: file.server.as_deref().and_then(saved_upload_owner),
                    attachment,
                })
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
fn before_draft(returned: String, draft: &str) -> String {
    if draft.trim().is_empty() {
        returned
    } else {
        format!("{returned}\n\n{draft}")
    }
}

impl Composer {
    /// Calls `visit(key, text, attachment count)` for every draft the composer holds: each
    /// parked one, then the live one under the active key.
    pub(crate) fn visit_drafts(&self, cx: &App, mut visit: impl FnMut(&str, &str, usize)) {
        for (key, draft) in self.drafts.parked_drafts() {
            visit(key, &draft.text, draft.attachments.len());
        }
        if let Some(key) = self.drafts.active_key() {
            let text = self.textarea.read(cx).value();
            visit(key, &text, self.attachments.len());
        }
    }

    /// What every draft holds that outlives a restart, by store key.
    pub(crate) fn saved_drafts(&self, cx: &App) -> Vec<(String, DraftContent)> {
        let mut saved: Vec<(String, DraftContent)> = self
            .drafts
            .parked_drafts()
            .map(|(key, draft)| {
                (
                    key.to_owned(),
                    saved_content(key, &draft.text, &draft.attachments),
                )
            })
            .collect();
        if let Some(key) = self.drafts.active_key() {
            let text = self.textarea.read(cx).value().to_string();
            saved.push((key.to_owned(), saved_content(key, &text, &self.attachments)));
        }
        saved
    }

    /// Puts a draft's text and attachments back under `key` (read from disk, or an undone
    /// discard). It shows when the composer next syncs to `key`.
    pub(crate) fn restore_draft(&mut self, key: &str, content: DraftContent) {
        let attachments =
            self.pending_attachments(draft_id_from_key(key).is_some(), content.attachments);
        self.drafts.park(
            key,
            ComposerDraft {
                text: content.text,
                attachments,
            },
        );
    }

    /// Replaces the live draft with its entry in `saved` (none empties it), without moving the
    /// keyboard: an update handover's outgoing app had the last word on it.
    pub(crate) fn replace_live_draft(
        &mut self,
        saved: &std::collections::HashMap<String, DraftContent>,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<'_, Self>,
    ) {
        let Some(key) = self.drafts.active_key() else {
            return;
        };
        let content = saved.get(key).cloned().unwrap_or_default();
        let new_thread = draft_id_from_key(key).is_some();
        self.attachments = self.pending_attachments(new_thread, content.attachments);
        self.textarea
            .update(cx, |input, cx| input.set_value(content.text, window, cx));
        self.on_draft_changed(cx);
        self.sync_inline_tokens(window, cx);
    }

    fn pending_attachments(
        &mut self,
        new_thread: bool,
        saved: Vec<DraftAttachment>,
    ) -> Vec<PendingAttachment> {
        saved
            .into_iter()
            .map(|saved| {
                let local_id = self.next_attachment_id;
                self.next_attachment_id = self.next_attachment_id.wrapping_add(1);
                PendingAttachment {
                    local_id,
                    name: saved.name,
                    size_bytes: saved.size_bytes,
                    status: match saved.attachment {
                        Some(descriptor) if !new_thread || saved.server.is_some() => {
                            AttachmentUploadStatus::Ready(descriptor)
                        }
                        _ => AttachmentUploadStatus::Error("Remove and reattach this file".into()),
                    },
                    source: None,
                    server: saved.server,
                }
            })
            .collect()
    }

    /// Puts a message whose send failed back under `key`: in the composer when `key` shows,
    /// else parked for that thread. What the user typed or attached since stays, after the
    /// message, so a send that comes back never overwrites a draft.
    pub(crate) fn return_unsent(
        &mut self,
        key: &str,
        text: String,
        attachments: Vec<conn_contract::ChatAttachment>,
        window: Option<&mut gpui_kit::Window>,
        cx: &mut gpui_kit::Context<'_, Self>,
    ) {
        let server = self.server.clone();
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
    /// it held, for an undo. The live draft clears on the next sync.
    pub(crate) fn discard_draft_key(&mut self, key: &str, cx: &App) -> Option<DraftContent> {
        let live = (self.drafts.active_key() == Some(key)).then(|| {
            self.forget_uploads();
            let text = self.textarea.read(cx).value().to_string();
            saved_content(key, &text, &self.attachments)
        });
        let parked = self.drafts.discard(key).map(|draft| {
            for file in &draft.attachments {
                if let Some(uploads) = self.queue_of(&file.server) {
                    let _ = uploads.forget(&[file.local_id.to_string()]);
                }
            }
            saved_content(key, &draft.text, &draft.attachments)
        });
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
    fn machine_upload_never_saves_credentials_as_the_file_owner() {
        let mut file = pending(1, AttachmentUploadStatus::Uploading(0.0));
        file.server =
            Some("https://user:synthetic-secret@example.test/?token=synthetic-value".into());
        let content = saved_content("draft:file-only", "", &[file]);
        assert!(content.has_content());
        assert!(content.attachments[0].server.is_none());
        assert!(content.attachments[0].attachment.is_none());
        assert!(
            !serde_json::to_string(&content)
                .expect("serializable")
                .contains("synthetic")
        );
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
            "thread:started",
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
