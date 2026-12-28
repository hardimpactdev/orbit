//! Annotations: the project's annotation list, and the pins made in the Browser, Device and Files
//! panels.
//!
//! A pin goes to `annotations.create` in the project of the thread that owns the panel tab it was
//! made in. It queues nowhere: a thread claims it (`annotations.claim`), and the record names that
//! thread in `claimedByThreadId`. The popover's Claim claims it for the thread that owns the
//! panel; Release and Complete act on any claim, so they also free a stuck one.
//!
//! Each pin names who made it: the live thread (`sourceThreadId`) or the new-thread draft
//! (`sourceDraftId`, which that draft's launch repeats so Conn Server moves the pin onto the new
//! thread). A thread or draft sees only its own pins and the project's legacy, ownerless ones.
//!
//! Move to… hands a pin to another thread with the Hub's `annotation:reassign`. Only a pin of an
//! Orbit-managed project lives in the Hub: its thread's environment reports, in its own server
//! config, the Orbit Project its Instance serves and the folder it serves, and the thread's
//! project is that folder (as Conn Server decides, `hub_annotations.rs`). A pin may move only to a
//! live thread of a project managed for the same Orbit Project, so it never lands in a list that
//! does not show it. Every environment is named by the id its own server reports, never by an
//! Orbit target id. The moved pin leaves this thread's list at once; the destination's own list
//! picks it up as its server lists it.

use std::collections::HashSet;

use conn_client::Connection;
use conn_desktop::orbit::tasks::{PreviewRequest, TaskPreview};
use conn_desktop::orbit::{
    AnnotationOwner, AnnotationReassign, AnnotationReassignError, OrbitAnnotationsClient,
};
use conn_state::{
    AnnotationRecord, AnnotationSource, BrowserTabId, ClaimChange, PanelOwner, QueueRequest,
};
use gpui_kit::Context;

use super::ConnMacApp;
use super::thread_links::LinkEnvironment;
use crate::panels::annotations::{
    AnnotationAction, CreateReply, MoveDestination, MoveTargets, movable_revision,
};

/// Move to… requests out to the Orbit Hub, and the client tests give the app in place of the
/// live Hub.
#[derive(Default)]
pub(super) struct AnnotationMoves {
    #[cfg(test)]
    client: Option<OrbitAnnotationsClient>,
    /// Annotations whose move is out: a second click sends nothing.
    in_flight: HashSet<String>,
}

/// Where a Hub-backed thread lives: the id its environment's server reports, and the Orbit
/// Project that environment's Instance serves.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HubHome {
    environment_id: String,
    orbit_project_id: i64,
}

/// Whether two folders are the same, as servers write them.
fn same_folder(a: &str, b: &str) -> bool {
    let trim = |path: &str| path.trim_end_matches('/').to_owned();
    !a.is_empty() && trim(a) == trim(b)
}

/// What the chat says when a Move to… fails.
fn move_failed(error: &AnnotationReassignError) -> String {
    let reason = match error {
        AnnotationReassignError::RevisionConflict { .. } => {
            "it changed since it was shown. Try again once it refreshes.".to_owned()
        }
        AnnotationReassignError::TaskArchived { .. } => "its task was archived.".to_owned(),
        AnnotationReassignError::NodeAccessRequired { .. } => {
            "this Mac has no access to that environment in Orbit.".to_owned()
        }
        AnnotationReassignError::NotFound { .. } => {
            "Orbit does not have it for this thread, or does not know that environment.".to_owned()
        }
        AnnotationReassignError::Unreachable { message } => {
            format!("Orbit did not answer ({message}).")
        }
        other => other.to_string(),
    };
    format!("Could not move the annotation: {reason}")
}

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

/// Whether `record` shows to `viewer`, as Conn Server lists it: a pin shows only in the thread or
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

impl ConnMacApp {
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
        let moves = self.annotation_move_targets();

        self.right_panel.update(cx, |panel, cx| {
            panel.set_annotations(shown, claimers, project_ready, moves, cx);
        });
    }

    /// Where the open thread's pins can move: nowhere for a new-thread draft or a thread whose
    /// pins stay on its Conn Server, else every other live thread of the same Orbit Project.
    fn annotation_move_targets(&self) -> MoveTargets {
        match self.annotation_viewer() {
            Some(AnnotationSource::Thread(thread)) if self.draft_session(&thread).is_none() => self
                .move_destinations(&thread)
                .map_or(MoveTargets::Unavailable, MoveTargets::Available),
            _ => MoveTargets::Unavailable,
        }
    }

    /// The server config of `environment` (`None` is the primary server).
    fn environment_config(
        &self,
        environment: Option<&str>,
    ) -> Option<&conn_state::providers::ServerConfigState> {
        match environment {
            None => Some(self.server_config.as_ref()),
            Some(target) => self.linked_server_config(target),
        }
    }

    /// Where `thread_id`'s pins live in the Hub: its environment names its own id and the Orbit
    /// Project its Instance serves, and the thread's project is the folder that server serves.
    /// `None` for every other thread: its pins stay on its Conn Server.
    fn hub_home(&self, thread_id: &str, live_only: bool) -> Option<HubHome> {
        let environment = self.linked_environment_of_thread(thread_id);
        let config = self.environment_config(environment)?;
        let environment_id = config.environment_id()?;
        let orbit_project_id = config.orbit_project_id()?;
        let cwd = config.cwd()?;
        let thread = if live_only {
            self.shell.thread(thread_id)?
        } else {
            self.shell.find_thread(thread_id)?
        };
        let project = self
            .shell
            .project_in_environment(environment, &thread.project_id)?;
        same_folder(&project.workspace_root, cwd).then(|| HubHome {
            environment_id: environment_id.to_owned(),
            orbit_project_id,
        })
    }

    /// The live threads a pin of `thread_id` can move to, or `None` when its pins are not in
    /// the Hub. Only threads managed for the same Orbit Project count, never `thread_id` itself.
    fn move_destinations(&self, thread_id: &str) -> Option<Vec<MoveDestination>> {
        let home = self.hub_home(thread_id, false)?;
        let mut destinations: Vec<MoveDestination> = self
            .shell
            .threads
            .iter()
            .filter(|thread| thread.id != thread_id)
            .filter_map(|thread| {
                let there = self.hub_home(&thread.id, true)?;
                (there.orbit_project_id == home.orbit_project_id).then(|| {
                    let environment_label = match self.linked_environment_of_thread(&thread.id) {
                        Some(target) => self.linked_environment_label(target),
                        None => self.primary_environment_label(),
                    };
                    MoveDestination {
                        environment_id: there.environment_id,
                        thread_id: thread.id.clone(),
                        title: thread.title.clone(),
                        environment_label,
                    }
                })
            })
            .collect();
        destinations.sort_by(|a, b| {
            (&a.environment_label, &a.title, &a.thread_id).cmp(&(
                &b.environment_label,
                &b.title,
                &b.thread_id,
            ))
        });
        Some(destinations)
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
            if self.panel_owner_of_draft(draft) != *owner {
                return Err(NOT_CONNECTED.to_owned());
            }
            let connection = self
                .connection_for_draft(draft)
                .filter(|_| !draft.project_id.is_empty())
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
            AnnotationAction::Reassign {
                id,
                expected_revision,
                to_environment_id,
                to_thread_id,
            } => {
                let to = AnnotationOwner::new(to_environment_id, to_thread_id);
                self.reassign_annotation(id, expected_revision, to, owner, cx);
            }
        }
    }

    /// The `annotation:reassign` request a Move to… of pin `id` from `owner`'s panel sends, or
    /// why it sends nothing. Everything is checked again here: the panel's thread is the one on
    /// screen, its pins live in the Hub, the pin is that thread's with the revision shown, and
    /// `to` is one of its destinations now.
    fn reassign_request(
        &self,
        id: &str,
        expected_revision: i64,
        to: &AnnotationOwner,
        owner: Option<&PanelOwner>,
    ) -> Result<AnnotationReassign, String> {
        const FAILED: &str = "Could not move the annotation";
        let owner = owner.ok_or_else(|| format!("{FAILED}: not connected."))?;
        let target = self
            .pin_target(owner)
            .map_err(|_| format!("{FAILED}: not connected."))?;
        let thread = target.thread.ok_or_else(|| {
            format!("{FAILED}: send this thread's first message, then move its pins.")
        })?;
        if self.layout.selected_thread_id.as_deref() != Some(thread.as_str()) {
            return Err(format!("{FAILED}: its thread is not open."));
        }
        let home = self
            .hub_home(&thread, false)
            .ok_or_else(|| format!("{FAILED}: only an Orbit-managed project's pins can move."))?;
        let record = self
            .shown_annotations()
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| format!("{FAILED}: it is no longer in this thread."))?;
        if record.source_thread_id.as_deref() != Some(thread.as_str())
            || movable_revision(&record) != Some(expected_revision)
        {
            return Err(format!(
                "{FAILED}: it changed since it was shown. Try again once it refreshes."
            ));
        }
        let known = self.move_destinations(&thread).is_some_and(|destinations| {
            destinations.iter().any(|destination| {
                destination.environment_id == to.environment_id
                    && destination.thread_id == to.thread_id
            })
        });
        if !known {
            return Err(format!(
                "{FAILED}: that thread is not another thread of this Orbit project."
            ));
        }
        Ok(AnnotationReassign {
            annotation_id: id.to_owned(),
            from: AnnotationOwner::new(home.environment_id, thread),
            expected_revision,
            to: to.clone(),
            task_id: None,
            attempt_id: None,
        })
    }

    /// Moves Hub-backed pin `id` from `owner`'s thread to thread `to`. On success it leaves this
    /// thread's list at once; on any failure it stays as it was and the chat says why.
    fn reassign_annotation(
        &mut self,
        id: String,
        expected_revision: i64,
        to: AnnotationOwner,
        owner: Option<PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        let request = match self.reassign_request(&id, expected_revision, &to, owner.as_ref()) {
            Ok(request) => request,
            Err(error) => {
                self.show_annotation_error(owner.as_ref(), error, cx);
                return;
            }
        };
        if !self.annotation_moves.in_flight.insert(id.clone()) {
            return;
        }
        let followed = self.annotation_subscription.as_ref().map(|subscription| {
            (
                subscription.environment.clone(),
                subscription.project_id.clone(),
            )
        });
        #[cfg(test)]
        let client = self.annotation_moves.client.clone();
        #[cfg(not(test))]
        let client: Option<OrbitAnnotationsClient> = None;
        let from_thread = request.from.thread_id.clone();
        cx.spawn(async move |this, cx| {
            let result = crate::live::RT
                .spawn(conn_desktop::orbit::reassign_annotation(client, request))
                .await
                .unwrap_or_else(|error| {
                    Err(AnnotationReassignError::Unreachable {
                        message: error.to_string(),
                    })
                });
            let _ = this.update(cx, |app, cx| {
                app.annotation_moves.in_flight.remove(&id);
                match result {
                    Ok(_) => app.forget_moved_annotation(&id, &from_thread, followed, cx),
                    Err(error) => {
                        eprintln!("annotation:reassign failed: {error}");
                        app.show_annotation_error(owner.as_ref(), move_failed(&error), cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Drops moved pin `id` of `thread` from the followed list, when that list is still the one
    /// it was moved from, and shows the list without it.
    fn forget_moved_annotation(
        &mut self,
        id: &str,
        thread: &str,
        followed: Option<(Option<String>, String)>,
        cx: &mut Context<'_, Self>,
    ) {
        let current = self.annotation_subscription.as_ref().map(|subscription| {
            (
                subscription.environment.clone(),
                subscription.project_id.clone(),
            )
        });
        if current.is_none() || current != followed {
            return;
        }
        self.annotations.retain(|record| {
            !(record.id == id && record.source_thread_id.as_deref() == Some(thread))
        });
        let project = current.map(|(_, project)| project);
        self.sync_annotations_state(project.as_deref(), cx);
    }

    /// Test helper: the Hub client Move to… uses instead of the live one.
    #[cfg(test)]
    pub(crate) fn set_annotation_reassign_client_for_test(
        &mut self,
        client: OrbitAnnotationsClient,
    ) {
        self.annotation_moves.client = Some(client);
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
