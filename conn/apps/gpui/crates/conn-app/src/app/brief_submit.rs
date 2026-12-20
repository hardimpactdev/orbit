//! Save draft and Save and start of a brief proposal card (`task:create`).
//!
//! [`ConnApp`] owns the whole flow; the chat only draws the state pushed to it and emits
//! [`crate::chat::ChatEvent::SubmitBrief`] and [`crate::chat::ChatEvent::DiscardBriefSubmission`].
//!
//! - Every proposal keeps one `submission_id`, minted once, in memory only (nothing outlives the
//!   app). Hub's idempotency key is that body `submission_id`: the same request again is answered
//!   with the task the first one saved, whether it was Save or Save and start.
//! - The exact draft sent is kept. Retry after no answer and Save and start after a confirmed
//!   Save resend that draft with the same `submission_id`, never a rebuilt one.
//! - Only Discard and start over forgets the `submission_id`; nothing else mints a new one, so a
//!   conflict or a lost reply never turns into a second task.
//! - Submissions are kept per Orbit account scope ([`SubmissionScope`]). An answer that arrives
//!   after the account, profile or Hub changed is never applied to what shows.

use std::collections::HashMap;

use conn_desktop::orbit::{OrbitTasksClient, TaskDraftSubmission, TaskSubmitError, TaskSummary};
use gpui_kit::Context;

use super::ConnApp;
use crate::chat::{
    BriefKey, BriefSubmissionView, BriefSubmitStatus, SavedBriefTask, draft_submission, source_link,
};

/// The Orbit account a submission belongs to: the bound profile and its binding, and the Hub
/// and account the last profile fetch confirmed. Any change makes earlier submissions and their
/// late answers stale.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SubmissionScope {
    profile_id: Option<i64>,
    binding_generation: u64,
    hub: Option<String>,
    account: Option<String>,
}

/// One proposal's submission under one scope.
#[derive(Clone, Debug)]
struct SubmissionEntry {
    /// Minted once; kept across Retry, Save and start after Save, and refusals.
    submission_id: String,
    /// The exact draft last sent while it may have saved a task (out, unanswered or saved).
    sent: Option<TaskDraftSubmission>,
    view: BriefSubmissionView,
    /// The request whose answer may still apply.
    request: u64,
}

/// The in-memory submission store and its Gateway client.
#[derive(Default)]
pub(super) struct BriefSubmissions {
    /// The Gateway client tests give the app in place of the live one.
    #[cfg(test)]
    client: Option<OrbitTasksClient>,
    entries: HashMap<(BriefKey, SubmissionScope), SubmissionEntry>,
    next_request: u64,
}

/// What a submit click sends, and with which `start`.
struct Outgoing {
    draft: TaskDraftSubmission,
    start: bool,
}

impl ConnApp {
    /// The Orbit account scope submissions are kept under now.
    pub(crate) fn submission_scope(&self) -> SubmissionScope {
        let confirmed = self.orbit.project_sync.confirmed_scope();
        SubmissionScope {
            profile_id: self.orbit.active_profile_id(),
            binding_generation: self.orbit.binding_generation,
            hub: confirmed.map(|(hub, _)| hub.to_owned()),
            account: confirmed.map(|(_, account)| account.to_owned()),
        }
    }

    /// Save draft (`start: false`), Save and start, or Retry of proposal `item` in `thread_id`.
    ///
    /// Nothing goes out while a request is out, from a read-only chat or another thread, while
    /// the edit does not validate, or once a saved task's start was requested.
    pub(crate) fn submit_brief(
        &mut self,
        thread_id: &str,
        item: &str,
        start: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let key = (
            (thread_id.to_owned(), item.to_owned()),
            self.submission_scope(),
        );
        let Some(outgoing) = self.brief_outgoing(&key, start, cx) else {
            return;
        };
        self.brief_submissions.next_request += 1;
        let request = self.brief_submissions.next_request;
        let Some(entry) = self.brief_submissions.entries.get_mut(&key) else {
            return;
        };
        entry.sent = Some(outgoing.draft.clone());
        entry.view.status = BriefSubmitStatus::InFlight { start };
        entry.view.has_source = outgoing.draft.source_link.is_some();
        entry.request = request;
        self.push_brief_submissions(cx);

        let client = self.brief_submission_client();
        let Outgoing { draft, start } = outgoing;
        cx.spawn(async move |this, cx| {
            let answer = match client {
                Ok(client) => crate::live::RT
                    .spawn(async move {
                        if start {
                            client.save_and_start_task(&draft).await
                        } else {
                            client.save_task_draft(&draft).await
                        }
                    })
                    .await
                    .unwrap_or_else(|error| {
                        Err(TaskSubmitError::Unreachable {
                            message: error.to_string(),
                        })
                    }),
                Err(message) => Err(TaskSubmitError::Rejected {
                    status: 0,
                    code: None,
                    message,
                }),
            };
            let _ = this.update(cx, |app, cx| {
                app.finish_brief_submission(&key, request, start, answer, cx);
            });
        })
        .detach();
    }

    /// The draft a click on `key` sends, keeping (or creating) its entry; `None` sends nothing.
    fn brief_outgoing(
        &mut self,
        key: &(BriefKey, SubmissionScope),
        start: bool,
        cx: &Context<'_, Self>,
    ) -> Option<Outgoing> {
        let ((thread_id, item), _) = key;
        let chat = self.chat.read(cx);
        if chat.is_read_only() {
            return None;
        }
        if let Some(entry) = self.brief_submissions.entries.get(key) {
            let view = &entry.view;
            match (&view.saved, &view.status) {
                (_, BriefSubmitStatus::InFlight { .. }) => return None,
                // No answer: Retry resends exactly what went out, with the same id.
                (_, BriefSubmitStatus::Unreachable { .. }) => {
                    let draft = entry.sent.clone()?;
                    return Some(Outgoing { draft, start });
                }
                // Saved: only Save and start of that very draft is left, until it is asked.
                (Some(saved), _) => {
                    if !start || saved.start_requested {
                        return None;
                    }
                    let draft = entry.sent.clone()?;
                    return Some(Outgoing { draft, start });
                }
                (None, BriefSubmitStatus::Idle | BriefSubmitStatus::Refused(_)) => {}
            }
        }
        // A new draft from the validated card, with the proposal's one submission id.
        let input = chat.brief_submit_input(thread_id, item).ok()?;
        let submission_id = self.brief_submissions.entries.get(key).map_or_else(
            || uuid::Uuid::new_v4().to_string(),
            |e| e.submission_id.clone(),
        );
        let link = source_link(input.environment_id.as_deref(), thread_id);
        let draft = draft_submission(&input.proposal, &submission_id, link).ok()?;
        self.brief_submissions
            .entries
            .entry(key.clone())
            .or_insert_with(|| SubmissionEntry {
                submission_id,
                sent: None,
                view: BriefSubmissionView::default(),
                request: 0,
            });
        Some(Outgoing { draft, start })
    }

    /// Applies Hub's answer to request `request` of `key`, unless the account changed meanwhile
    /// or a later request replaced it.
    fn finish_brief_submission(
        &mut self,
        key: &(BriefKey, SubmissionScope),
        request: u64,
        start: bool,
        answer: Result<TaskSummary, TaskSubmitError>,
        cx: &mut Context<'_, Self>,
    ) {
        let current = self.submission_scope() == key.1;
        let Some(entry) = self.brief_submissions.entries.get_mut(key) else {
            return;
        };
        if entry.request != request {
            return;
        }
        if !current {
            // A stale answer is not shown. Back under that account the card can only Retry, which
            // the same id answers with whatever the first request did.
            log::info!("brief submission answer dropped: the Orbit account changed");
            entry.view.status = BriefSubmitStatus::Unreachable {
                start,
                message: "The Orbit account changed before Orbit answered.".to_owned(),
            };
            self.push_brief_submissions(cx);
            return;
        }
        match answer {
            Ok(task) => {
                entry.view.saved = Some(SavedBriefTask::of(&task));
                entry.view.status = BriefSubmitStatus::Idle;
            }
            Err(TaskSubmitError::Unreachable { message }) => {
                entry.view.status = BriefSubmitStatus::Unreachable { start, message };
            }
            Err(refusal) => {
                // Definitive: nothing was saved by this request, so the editor opens again. A
                // saved task keeps its draft for a later Save and start.
                if entry.view.saved.is_none() {
                    entry.sent = None;
                }
                entry.view.status = BriefSubmitStatus::Refused(refusal);
            }
        }
        self.push_brief_submissions(cx);
    }

    /// Discard and start over: forgets an unanswered or conflicting submission of `item`, so its
    /// editor unlocks and the next one gets a new `submission_id`. A saved task or a request
    /// still out is never forgotten.
    pub(crate) fn discard_brief_submission(
        &mut self,
        thread_id: &str,
        item: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let key = (
            (thread_id.to_owned(), item.to_owned()),
            self.submission_scope(),
        );
        let Some(entry) = self.brief_submissions.entries.get(&key) else {
            return;
        };
        let discardable = entry.view.saved.is_none()
            && matches!(
                entry.view.status,
                BriefSubmitStatus::Unreachable { .. }
                    | BriefSubmitStatus::Refused(TaskSubmitError::SubmissionConflict { .. })
            );
        if discardable {
            self.brief_submissions.entries.remove(&key);
            self.push_brief_submissions(cx);
        }
    }

    /// Opens the source thread of a saved proposal's draft, after checking access again.
    pub(crate) fn open_brief_source(
        &mut self,
        thread_id: &str,
        item: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let scope = self.submission_scope();
        let key = ((thread_id.to_owned(), item.to_owned()), scope.clone());
        let link = self
            .brief_submissions
            .entries
            .get(&key)
            .filter(|entry| entry.view.saved.is_some())
            .and_then(|entry| entry.sent.as_ref()?.source_link.clone());
        match link {
            Some(link) => {
                let _ = self.open_source_thread(&link, &scope, cx);
            }
            None => self.show_link_refusal(
                "This draft names no source thread this account can open.".to_owned(),
                cx,
            ),
        }
    }

    /// Hands the chat every submission of the current account scope.
    pub(super) fn push_brief_submissions(&mut self, cx: &mut Context<'_, Self>) {
        let scope = self.submission_scope();
        let views: HashMap<BriefKey, BriefSubmissionView> = self
            .brief_submissions
            .entries
            .iter()
            .filter(|((_, entry_scope), _)| *entry_scope == scope)
            .map(|((key, _), entry)| (key.clone(), entry.view.clone()))
            .collect();
        self.chat
            .update(cx, |chat, cx| chat.set_brief_submissions(views, cx));
    }

    fn brief_submission_client(&self) -> Result<OrbitTasksClient, String> {
        #[cfg(test)]
        if let Some(client) = &self.brief_submissions.client {
            return Ok(client.clone());
        }
        if conn_ui::in_test() {
            return Err("The Orbit Gateway is not available in tests.".to_owned());
        }
        OrbitTasksClient::live()
            .map_err(|error| format!("The Orbit Gateway is unreachable: {error}"))
    }

    /// Submits briefs through `client` instead of the live Gateway.
    #[cfg(test)]
    pub(crate) fn set_brief_submission_client_for_test(&mut self, client: OrbitTasksClient) {
        self.brief_submissions.client = Some(client);
    }

    /// The `submission_id` and exact draft last sent for `item` of `thread_id` now.
    #[cfg(test)]
    pub(crate) fn brief_submission_for_test(
        &self,
        thread_id: &str,
        item: &str,
    ) -> Option<(String, Option<TaskDraftSubmission>)> {
        let key = (
            (thread_id.to_owned(), item.to_owned()),
            self.submission_scope(),
        );
        self.brief_submissions
            .entries
            .get(&key)
            .map(|entry| (entry.submission_id.clone(), entry.sent.clone()))
    }

    /// Another Orbit profile binding, as a profile switch would make.
    #[cfg(test)]
    pub(crate) fn switch_orbit_binding_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.orbit.binding_generation += 1;
        self.push_brief_submissions(cx);
    }
}
