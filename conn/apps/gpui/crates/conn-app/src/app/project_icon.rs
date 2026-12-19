//! Editing a Hub Project's shared icon from the sidebar (`sidebar/project_icon_editor.rs`).
//!
//! Save writes `PATCH /api/v1/projects/{slug}` through `conn-orbit`'s typed icon writer against
//! the revision the live `project-sync` snapshot confirmed. Success reads the snapshot again, so
//! every surface (rows, filter menu, header) draws the Hub's answer. A `409` reads it again too
//! and leaves the editor open on the Hub's current icon: only another Save writes.

use conn_desktop::orbit::projects::{OrbitProjectIcon, ProjectIconWriteError, ProjectIconWritten};
use gpui_kit::Context;

use super::ConnApp;
use crate::sidebar::project_icon_editor::{IconEditorStatus, ProjectIconEditor};

/// The answer to one icon write, with what it was started under.
pub(crate) struct ProjectIconSaved {
    request: u64,
    generation: u64,
    result: Result<ProjectIconWritten, ProjectIconWriteError>,
}

impl ConnApp {
    /// Opens the icon editor on Hub Project `project_id`, closing the filter menu. An editor
    /// opened on cached identity reads the Hub first; it saves only against a live revision.
    pub(crate) fn open_project_icon_editor(&mut self, project_id: i64, cx: &mut Context<'_, Self>) {
        let Some(hub) = self.shell.hub_filings() else {
            return;
        };
        let Some(project) = hub.project(project_id) else {
            return;
        };
        let editor = ProjectIconEditor::open(project, !hub.is_cached());
        let awaiting = editor.status == IconEditorStatus::AwaitingLive;
        self.project_icon_editor = Some(editor);
        self.sidebar_filter_menu_open = false;
        if awaiting {
            self.read_project_sync_for_icon(cx);
        }
        cx.notify();
    }

    /// Changes the open draft (a pick, a color, a tab, a clear). Never writes.
    pub(crate) fn edit_project_icon(
        &mut self,
        edit: impl FnOnce(&mut ProjectIconEditor),
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(editor) = self.project_icon_editor.as_mut() {
            edit(editor);
            cx.notify();
        }
    }

    /// Closes the editor without writing. An answer to a write already sent still refreshes.
    pub(crate) fn close_project_icon_editor(&mut self, cx: &mut Context<'_, Self>) {
        if self.project_icon_editor.take().is_some() {
            cx.notify();
        }
    }

    /// The open editor.
    #[cfg(test)]
    pub(crate) fn project_icon_editor(&self) -> Option<&ProjectIconEditor> {
        self.project_icon_editor.as_ref()
    }

    /// Writes the draft against the editor's confirmed revision. Does nothing unless the editor
    /// may save ([`ProjectIconEditor::can_save`]): never with a guessed revision.
    pub(crate) fn save_project_icon(&mut self, cx: &mut Context<'_, Self>) {
        let Some(editor) = self.project_icon_editor.as_mut() else {
            return;
        };
        if !editor.can_save() {
            return;
        }
        let Some((client, generation)) = self.orbit.project_sync.icon_writer() else {
            editor.status = IconEditorStatus::Failed("Orbit is not connected.".to_owned());
            cx.notify();
            return;
        };
        self.project_icon_writes += 1;
        let request = self.project_icon_writes;
        editor.request = request;
        editor.status = IconEditorStatus::Saving;
        let slug = editor.slug.clone();
        let icon: Option<OrbitProjectIcon> = editor.draft.clone();
        let revision = editor.expected_revision;
        cx.notify();
        let write = async move {
            client
                .write_project_icon(&slug, icon.as_ref(), revision)
                .await
        };
        if cfg!(test) {
            // The scripted Gateway answers at once; tests see the whole round trip in one call.
            let result = futures::executor::block_on(write);
            self.finish_project_icon_save(
                ProjectIconSaved {
                    request,
                    generation,
                    result,
                },
                cx,
            );
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = match crate::live::RT.spawn(write).await {
                Ok(result) => result,
                Err(err) => Err(ProjectIconWriteError::Gateway(
                    conn_desktop::orbit::ProfileError::Unreachable(err.to_string()),
                )),
            };
            let saved = ProjectIconSaved {
                request,
                generation,
                result,
            };
            let _ = this.update(cx, |app, cx| app.finish_project_icon_save(saved, cx));
        })
        .detach();
    }

    /// Applies a write's answer: success closes the editor, a `409` waits for the refreshed
    /// icon. Either reads the Hub's snapshot again. An answer for another Hub identity, or for
    /// an editor closed or saved again since, only refreshes.
    pub(crate) fn finish_project_icon_save(
        &mut self,
        saved: ProjectIconSaved,
        cx: &mut Context<'_, Self>,
    ) {
        let current = saved.generation == self.orbit.project_sync.generation();
        let editor = self
            .project_icon_editor
            .as_mut()
            .filter(|editor| current && editor.request == saved.request);
        if let Some(editor) = editor {
            match &saved.result {
                Ok(_) => self.project_icon_editor = None,
                Err(ProjectIconWriteError::Conflict { .. }) => {
                    editor.status = IconEditorStatus::Conflict;
                }
                Err(ProjectIconWriteError::MissingRevision) => {
                    editor.expected_revision = None;
                    editor.status = IconEditorStatus::AwaitingLive;
                }
                Err(error) => {
                    eprintln!("conn: Orbit Project icon write failed: {error}");
                    editor.status = IconEditorStatus::Failed(error.to_string());
                }
            }
        }
        if current {
            self.read_project_sync_for_icon(cx);
        }
        cx.notify();
    }

    /// A live read was applied (or failed, `read_ok == false`): an editor waiting on the Hub
    /// adopts the Project's current icon and revision. A failed read after a `409` asks for a
    /// deliberate retry; the next Save, still on the old revision, conflicts and reads again.
    pub(crate) fn sync_project_icon_editor(&mut self, read_ok: bool) {
        let Some(editor) = self.project_icon_editor.as_mut() else {
            return;
        };
        let live = self
            .orbit
            .project_sync
            .filings()
            .filter(|filings| !filings.is_cached());
        match live {
            Some(filings) if read_ok => editor.adopt_live(filings.project(editor.project_id)),
            _ if !read_ok && editor.status == IconEditorStatus::Conflict => {
                editor.status = IconEditorStatus::Failed(
                    "The icon changed in Orbit and could not be read. Try again.".to_owned(),
                );
            }
            _ => {}
        }
    }

    /// Reads the Hub's snapshot for the editor. Tests read it through the installed scripted
    /// Gateway at once.
    fn read_project_sync_for_icon(&mut self, cx: &mut Context<'_, Self>) {
        if cfg!(test) {
            if let Some(reader) = self.orbit.project_sync.reader() {
                let read = futures::executor::block_on(reader.read());
                self.apply_project_sync(read, cx);
            }
            return;
        }
        self.refresh_project_sync(cx);
    }
}
