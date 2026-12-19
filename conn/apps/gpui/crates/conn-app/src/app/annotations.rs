//! Annotations: the project's annotation list, and the pins made in the Browser, Device and Files
//! panels.
//!
//! A pin goes to `annotations.create` in the project of the thread that owns the panel tab it was
//! made in. It queues nowhere: a thread claims it (`annotations.claim`), and the record names that
//! thread in `claimedByThreadId`. The popover's Claim claims it for the thread that owns the
//! panel; Release and Complete act on any claim, so they also free a stuck one.
//!
//! Each pin names who made it: the live thread (`sourceThreadId`) or the new-thread draft
//! (`sourceDraftId`, which that draft's launch repeats so Station moves the pin onto the new
//! thread). A thread or draft sees only its own pins and the project's legacy, ownerless ones.

use conn_client::Connection;
use conn_desktop::orbit::tasks::{PreviewRequest, TaskPreview};
use conn_state::{
    AnnotationRecord, AnnotationSource, BrowserTabId, ClaimChange, PanelOwner, QueueRequest,
};
use gpui_kit::Context;

use super::ConnApp;
use super::thread_links::LinkEnvironment;
use crate::panels::annotations::{AnnotationAction, CreateReply};

/// The project queue the app follows: the open thread's project on the environment that owns
/// it (`None` is the primary server), and the connection it subscribed on.
pub(super) struct AnnotationSubscription {
    environment: Option<String>,
    project_id: String,
    connection: Option<Connection>,
}

impl AnnotationSubscription {
    /// Whether this follows `project_id` of `environment` over `connection`.
    fn is(
        &self,
        environment: Option<&str>,
        project_id: &str,
        connection: Option<&Connection>,
    ) -> bool {
        self.environment.as_deref() == environment
            && self.project_id == project_id
            && match (&self.connection, connection) {
                (Some(a), Some(b)) => a.same_connection(b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Where an annotation action from a panel goes: the connection and project of the thread (or
/// draft) that owns the panel, and that thread.
struct PinTarget {
    connection: Connection,
    project_id: String,
    /// The thread a Claim claims for. `None` for a new-thread draft: it has no thread yet.
    thread: Option<String>,
    /// Who a new pin belongs to: the live thread, or the draft whose launch takes it over.
    source: AnnotationSource,
}

/// Whether `record` shows to `viewer`, as Station lists it: a pin shows only in the thread or
/// draft that made it, and a legacy pin naming neither shows in every thread of its project.
/// With no viewer only legacy pins show.
fn shows_to(record: &AnnotationRecord, viewer: Option<&AnnotationSource>) -> bool {
    match (&record.source_thread_id, &record.source_draft_id, viewer) {
        (None, None, _) => true,
        (Some(thread), _, Some(AnnotationSource::Thread(viewer))) => thread == viewer,
        (_, Some(draft), Some(AnnotationSource::Draft(viewer))) => draft == viewer,
        _ => false,
    }
}

/// What the app says when a pin cannot be saved because no server is reachable.
const NOT_CONNECTED: &str = "Could not save the annotation: not connected.";

/// What the chat says before the server's reason when `change` fails.
fn claim_failed(change: ClaimChange) -> &'static str {
    match change {
        ClaimChange::Claim => "Could not claim the annotation",
        ClaimChange::Release => "Could not release the annotation",
        ClaimChange::Complete => "Could not complete the annotation",
    }
}

impl ConnApp {
    /// Synchronizes `annotations.subscribe` for the active project on the environment that owns
    /// the open thread, and pushes the list into the Browser and Device panels.
    pub(super) fn sync_annotations_state(
        &mut self,
        project_id: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let environment = self.context_environment();
        let connection = match environment.as_deref() {
            Some(environment) => self.linked_connection(environment),
            None => self.connection.clone(),
        };
        let current = match (&self.annotation_subscription, project_id) {
            (Some(subscription), Some(project_id)) => {
                subscription.is(environment.as_deref(), project_id, connection.as_ref())
            }
            (None, None) => true,
            _ => false,
        };
        if !current {
            if let Some(old) = self.annotation_subscription.take()
                && let Some(conn) = &old.connection
            {
                conn.unsubscribe_annotations(&old.project_id);
            }
            // Another environment's or project's annotations are never shown for this one.
            self.annotations.clear();
            if let Some(project_id) = project_id {
                if let Some(conn) = &connection {
                    conn.subscribe_annotations(project_id);
                }
                self.annotation_subscription = Some(AnnotationSubscription {
                    environment,
                    project_id: project_id.to_owned(),
                    connection,
                });
            }
        }

        let project_ready = self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| subscription.connection.is_some());
        let shown = self.shown_annotations();
        let claimers = conn_state::claimer_titles(&shown, |thread_id| {
            self.shell
                .find_thread(thread_id)
                .map(|thread| thread.title.clone())
        });

        self.right_panel.update(cx, |panel, cx| {
            panel.set_annotations(shown, claimers, project_ready, cx);
        });
    }

    /// Who the followed list is shown to: the open thread, else the open new-thread draft.
    /// Both sit on the followed environment, since that is the one [`Self::context_environment`]
    /// picks for them.
    fn annotation_viewer(&self) -> Option<AnnotationSource> {
        if let Some(thread_id) = self.layout.selected_thread_id.as_deref() {
            return Some(AnnotationSource::Thread(thread_id.to_owned()));
        }
        self.draft
            .as_ref()
            .map(|draft| AnnotationSource::Draft(draft.draft_id.clone()))
    }

    /// The pins of the followed project the open thread or draft sees: its own, and legacy
    /// ones with no owner. A sibling thread's or draft's pins never show.
    fn shown_annotations(&self) -> Vec<AnnotationRecord> {
        let viewer = self.annotation_viewer();
        self.annotations
            .iter()
            .filter(|record| shows_to(record, viewer.as_ref()))
            .cloned()
            .collect()
    }

    /// Whether thread `id` holds a claim on an annotation the panels show, so its title is
    /// drawn as that annotation's claimer.
    pub(super) fn holds_shown_claim(&self, id: &str) -> bool {
        let viewer = self.annotation_viewer();
        self.annotations.iter().any(|record| {
            record.status == conn_contract::AnnotationStatus::InProgress
                && record.claimed_by_thread_id.as_deref() == Some(id)
                && shows_to(record, viewer.as_ref())
        })
    }

    /// Takes a list snapshot from `environment` (`None` is the primary server). Only the
    /// followed project on that same environment counts: two environments can share a project id.
    pub(super) fn apply_annotation_snapshot(
        &mut self,
        environment: Option<&str>,
        project_id: &str,
        annotations: Vec<conn_state::AnnotationRecord>,
    ) {
        if self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| {
                subscription.environment.as_deref() == environment
                    && subscription.project_id == project_id
            })
        {
            self.annotations = annotations;
        }
    }

    /// Forgets the followed list, as a new primary connection starts.
    pub(super) fn reset_annotations(&mut self) {
        self.annotation_subscription = None;
        self.annotations.clear();
    }

    /// The thread (or draft) that owns the panel an annotation action came from: the one holding
    /// browser tab `browser`, else the panel on screen (the Device panel, or Files).
    pub(super) fn annotation_owner(&self, browser: Option<BrowserTabId>) -> Option<PanelOwner> {
        match browser {
            Some(id) => self
                .thread_panels
                .owner_of_browser(id, &self.right_panel_tabs),
            None => self.thread_panels.owner().cloned(),
        }
    }

    /// Opens Orbit task `task_id`'s live preview in the Browser panel of the thread holding
    /// browser tab `browser` (else the panel on screen), as [`Self::open_task_preview`] does.
    /// It takes no address: a pin's capture names the page it was made on, which is never a
    /// destination, and the preview's address comes only from Hub's fresh read.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the Tasks panel's bridge action that calls it lands outside slice 8D-2"
        )
    )]
    pub(crate) fn open_task_preview_from(
        &mut self,
        browser: Option<BrowserTabId>,
        task_id: i64,
        shown: Option<TaskPreview>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(owner) = self.annotation_owner(browser) else {
            self.refuse_task_preview(None, "This panel belongs to no thread.", cx);
            return;
        };
        self.open_task_preview(owner, task_id, shown, cx);
    }

    /// The request to open task `task_id`'s preview in `owner`'s panel: only a thread on its own
    /// environment asks (a new-thread draft has no thread Orbit could name), and it counts as
    /// the task's maker when it holds the task's receipt.
    pub(super) fn task_preview_request(
        &self,
        owner: &PanelOwner,
        task_id: i64,
        shown: Option<TaskPreview>,
    ) -> Result<PreviewRequest, &'static str> {
        if self.draft_session(&owner.thread).is_some()
            || self.panel_owner_of_thread(&owner.thread) != *owner
        {
            return Err("This panel belongs to no thread.");
        }
        let thread_made_task = self
            .thread(&owner.thread)
            .is_some_and(|thread| thread.task_links.links.contains_key(&task_id));
        Ok(PreviewRequest {
            task_id,
            thread_id: owner.thread.clone(),
            thread_made_task,
            shown,
        })
    }

    /// Whether environment id `id`, as an Orbit agent row names it, is `owner`'s environment.
    pub(super) fn names_owner_environment(&self, id: &str, owner: &PanelOwner) -> bool {
        match self.link_environment(id) {
            LinkEnvironment::Primary => owner.environment == self.primary_panel_environment(),
            LinkEnvironment::Target(target) => owner.environment == target,
            LinkEnvironment::Unknown => false,
        }
    }

    /// Where an annotation action from `owner`'s panel goes. Only `owner`'s own environment
    /// counts: a thread with the same id elsewhere never gets it.
    fn pin_target(&self, owner: &PanelOwner) -> Result<PinTarget, String> {
        if let Some(draft) = self.draft_session(&owner.thread) {
            if self.panel_owner_of_draft(&draft.draft_id, &draft.project_id) != *owner {
                return Err(NOT_CONNECTED.to_owned());
            }
            let connection = self
                .connection_for_project(&draft.project_id)
                .ok_or_else(|| NOT_CONNECTED.to_owned())?;
            return Ok(PinTarget {
                connection,
                project_id: draft.project_id.clone(),
                thread: None,
                source: AnnotationSource::Draft(draft.draft_id.clone()),
            });
        }
        if self.panel_owner_of_thread(&owner.thread) != *owner {
            return Err(NOT_CONNECTED.to_owned());
        }
        let project_id = self
            .shell
            .find_thread(&owner.thread)
            .map(|thread| thread.project_id.clone())
            // A linked thread opened before its environment's list arrived: the followed
            // project is the open thread's.
            .or_else(|| {
                (self.layout.selected_thread_id.as_deref() == Some(owner.thread.as_str()))
                    .then(|| {
                        self.annotation_subscription
                            .as_ref()
                            .map(|subscription| subscription.project_id.clone())
                    })
                    .flatten()
            })
            .ok_or_else(|| "Could not save the annotation: its thread is gone.".to_owned())?;
        let connection = self
            .connection_for_thread(&owner.thread)
            .ok_or_else(|| NOT_CONNECTED.to_owned())?;
        Ok(PinTarget {
            connection,
            project_id,
            thread: Some(owner.thread.clone()),
            source: AnnotationSource::Thread(owner.thread.clone()),
        })
    }

    /// Shows `error` in the chat when `owner`'s thread or draft is still on screen; the panel
    /// shows it next to the pin either way.
    pub(super) fn show_annotation_error(
        &mut self,
        owner: Option<&PanelOwner>,
        error: String,
        cx: &mut Context<'_, Self>,
    ) {
        if owner.is_some_and(|owner| self.thread_panels.owner() != Some(owner)) {
            return;
        }
        self.chat
            .update(cx, |chat, cx| chat.set_error(Some(error), cx));
    }

    pub(super) fn handle_annotation_action(
        &mut self,
        action: AnnotationAction,
        owner: Option<PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            AnnotationAction::Create { capture, reply } => {
                self.create_annotation(capture, owner, reply, cx);
            }
            AnnotationAction::Remove { ids } => {
                if ids.is_empty() {
                    return;
                }
                let Some(target) = owner.as_ref().and_then(|o| self.pin_target(o).ok()) else {
                    return;
                };
                let request =
                    QueueRequest::RemoveAnnotations(conn_contract::AnnotationRemoveInput {
                        project_id: target.project_id,
                        ids: Some(ids),
                        scope: None,
                    });
                self.send_annotation_request(target.connection, request, None, cx);
            }
            AnnotationAction::ChangeClaim { id, change } => {
                self.change_annotation_claim(&id, change, owner, cx);
            }
        }
    }

    /// Claims annotation `id` for the thread that owns the panel, or releases or completes it.
    fn change_annotation_claim(
        &mut self,
        id: &str,
        change: ClaimChange,
        owner: Option<PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        let failed = claim_failed(change);
        let target = owner
            .as_ref()
            .ok_or_else(|| format!("{failed}: not connected."))
            .and_then(|owner| {
                self.pin_target(owner)
                    .map_err(|_| format!("{failed}: not connected."))
            });
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                self.show_annotation_error(owner.as_ref(), error, cx);
                return;
            }
        };
        let Some(request) = conn_state::claim_change_request(
            &target.project_id,
            id,
            change,
            target.thread.as_deref(),
        ) else {
            // Only Claim needs a thread, and a new-thread draft has none until it sends.
            self.show_annotation_error(
                owner.as_ref(),
                format!("{failed}: send this thread's first message, then claim it."),
                cx,
            );
            return;
        };
        self.send_annotation_request(target.connection, request, Some(failed), cx);
    }

    /// Saves a pin made in `owner`'s panel in that thread's project, owned by that thread or
    /// draft. Without an owner nothing is sent: an ownerless pin would show in every sibling.
    fn create_annotation(
        &mut self,
        capture: conn_contract::AnnotationCapture,
        owner: Option<PanelOwner>,
        reply: Option<CreateReply>,
        cx: &mut Context<'_, Self>,
    ) {
        let target = owner
            .as_ref()
            .ok_or_else(|| NOT_CONNECTED.to_owned())
            .and_then(|owner| self.pin_target(owner));
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                if let Some(reply) = &reply {
                    reply.send(Err(error.clone()), cx);
                }
                self.show_annotation_error(owner.as_ref(), error, cx);
                return;
            }
        };
        let request =
            conn_state::create_owned_annotation(&target.project_id, capture, target.source);
        let Some((method, payload)) = request.rpc() else {
            return;
        };
        let connection = target.connection;
        cx.spawn(async move |this, cx| {
            let result = crate::live::RT
                .spawn(async move { connection.call_json(method, payload).await })
                .await;
            let _ = this.update(cx, |app, cx| {
                let outcome = match result {
                    Ok(Ok(value)) => {
                        conn_contract::from_json::<conn_contract::AnnotationCreateResult>(value)
                            .map(|created| created.annotation)
                            .map_err(|err| format!("Could not save the annotation: {err}"))
                    }
                    Ok(Err(err)) => {
                        eprintln!("annotations.create failed: {err}");
                        Err(format!(
                            "Could not save the annotation: {}",
                            crate::commands::format_client_error(&err)
                        ))
                    }
                    Err(err) => Err(format!("Could not save the annotation: {err}")),
                };
                if let Err(error) = &outcome {
                    app.show_annotation_error(owner.as_ref(), error.clone(), cx);
                }
                if let Some(reply) = &reply {
                    reply.send(outcome, cx);
                }
            });
        })
        .detach();
    }

    /// Sends an annotation request (`annotations.remove`, `.update`, `.claim`, `.release`,
    /// `.complete`) and shows a refusal in the chat. `failed` is what the chat says before the
    /// server's reason.
    pub(super) fn send_annotation_request(
        &mut self,
        connection: Connection,
        request: QueueRequest,
        failed: Option<&'static str>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((method, payload)) = request.rpc() else {
            return;
        };
        let generation = self.connection_gen;
        cx.spawn(async move |this, cx| {
            let result = crate::live::RT
                .spawn(async move { connection.call_json(method, payload).await })
                .await;
            let failed = failed.unwrap_or("Could not change the annotation");
            let error = match result {
                Ok(Ok(_)) => return,
                Ok(Err(err)) => {
                    eprintln!("{method} failed: {err}");
                    format!("{failed}: {}", crate::commands::format_client_error(&err))
                }
                Err(err) => format!("{failed}: {err}"),
            };
            let _ = this.update(cx, |app, cx| {
                if app.connection_gen != generation {
                    return;
                }
                app.chat
                    .update(cx, |chat, cx| chat.set_error(Some(error), cx));
            });
        })
        .detach();
    }
}
