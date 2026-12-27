//! The brief proposal card: an Orbit task brief an agent proposed with `propose_orbit_task_brief`,
//! before any Hub task exists, and its editable preview.
//!
//! - The card reads only the validated proposal the thread holds
//!   ([`conn_state::ThreadState::brief_proposal`]). It never reads chat messages, the tool row's
//!   raw output, attachments, files or diffs, so nothing private reaches the preview.
//! - A proposal is never a task. The card has no task id, no task link and no Hub status, and it
//!   never becomes a [`conn_state::TimelineEntry::OrbitTask`] card.
//! - Edits live in memory only, keyed by thread and proposal item ([`BriefKey`]). Every change is
//!   checked again with [`OrbitTaskBriefProposal::parse`], which also recomputes `readiness`, and
//!   the preview is the draft's [`OrbitTaskBriefProposal::render_brief`]. Cancel drops the edit
//!   and the original proposal shows again. Nothing is saved, sent to Hub or run.
//! - The confirmed `base_ref` and full `base_commit` always show as proposed. An edit never
//!   changes them, so a branch that moves later never replaces the confirmed base.
//! - A read-only chat (a task agent's page) shows the proposal without Edit.
//! - Save draft and Save and start belong to [`crate::app::ConnMacApp`]: it owns the Orbit client,
//!   the in-memory submission store and the account guard, and pushes each step back with
//!   [`ChatView::set_brief_submissions`]. The card only draws that state and emits
//!   [`super::ChatEvent::SubmitBrief`], [`super::ChatEvent::DiscardBriefSubmission`],
//!   [`super::ChatEvent::OpenTask`] and [`super::ChatEvent::OpenBriefSource`].
//! - A request in flight, a request without an answer, and a saved task lock the editor: the
//!   card then shows exactly the draft that was sent.

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};

use conn_contract::brief_proposal::{
    Deliverable, FieldError, FileChange, Guardrail, GuardrailKind, OrbitTaskBriefProposal,
    ProposalObjective, Readiness,
};
use conn_desktop::orbit::{TaskDraftSubmission, TaskSubmitError, TaskSummary, TaskTodoReadiness};
use conn_state::{ThreadState, TimelineEntry};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Subscription,
    TestSupportExt as _, Window, div, px,
};

use super::card_face::{
    CARD_LINE_PX, CARD_META_LINE_PX, CARD_TEXT_PX, CHECKLIST, CardFace, card_body, card_colors,
    card_header, card_shell,
};
use super::color::{hsla, hsla_alpha, prose_foreground};
use super::{ChatEvent, ChatView, icons, markdown};
use crate::a11y::ConnA11yExt as _;
use crate::theme::MONO_FONT;

/// An edit's key: the thread, then the proposal's tool item.
pub(crate) type BriefKey = (String, String);

/// The longest `source_link` sent, in bytes.
const SOURCE_LINK_MAX: usize = 200;

/// The private source reference of a draft proposed in `thread_id` on `environment_id`:
/// `conn://thread/<env>/<thread>`, in any build, since other machines open it. `None` without an environment, or when the link would be
/// longer than [`SOURCE_LINK_MAX`] or hold anything but `[A-Za-z0-9._~:/-]`.
pub(crate) fn source_link(environment_id: Option<&str>, thread_id: &str) -> Option<String> {
    let environment = environment_id.filter(|e| !e.is_empty())?;
    if thread_id.is_empty() {
        return None;
    }
    let link = conn_desktop::control::format_thread_link(environment, thread_id);
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._~:/-".contains(&b);
    (link.len() <= SOURCE_LINK_MAX && link.bytes().all(allowed)).then_some(link)
}

/// The `task:create` draft of a validated `proposal`: its Project id, title and rendered brief,
/// a Backlog status, the confirmed base and excluded changes, `submission_id` and
/// `source_link`. Nothing else of the thread goes in. `Err` names each missing required field.
pub(crate) fn draft_submission(
    proposal: &OrbitTaskBriefProposal,
    submission_id: &str,
    source_link: Option<String>,
) -> Result<TaskDraftSubmission, Vec<String>> {
    let mut missing = Vec::new();
    let project_id = u64::try_from(proposal.project.id).ok().filter(|id| *id > 0);
    if project_id.is_none() {
        missing.push("project_id: must be a Project id, a whole number from 1".to_owned());
    }
    let title = proposal.title.trim();
    if title.is_empty() {
        missing.push("title: is required".to_owned());
    }
    let brief = proposal.render_brief();
    if brief.trim().is_empty() {
        missing.push("brief: is required".to_owned());
    }
    let objectives = proposal.submission_objectives();
    if !ProposalObjective::valid_list(&objectives) {
        missing.push("Provide a verifiable objective for each proposed area.".to_owned());
    }
    let (Some(project_id), true) = (project_id, missing.is_empty()) else {
        return Err(missing);
    };
    Ok(TaskDraftSubmission {
        project_id,
        objectives,
        title: title.to_owned(),
        brief,
        status: Some("backlog".to_owned()),
        issue: None,
        mode: None,
        runner: None,
        submission_id: Some(submission_id.to_owned()),
        repo: Some(proposal.repo.clone()),
        base_ref: Some(proposal.base_ref.clone()),
        base_commit: Some(proposal.base_commit.clone()),
        excluded_changes: Some(proposal.excluded_changes.clone()),
        source_link,
    })
}

/// The task Hub saved for a proposal, as its `task:create` answer reported it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedBriefTask {
    pub(crate) id: i64,
    /// Hub's status, such as `Backlog`.
    pub(crate) status: String,
    /// Hub's own todo readiness, apart from the editor's checks. `None` from an older Hub.
    pub(crate) todo_readiness: Option<TaskTodoReadiness>,
    /// Why a requested start waits, such as a queued VM.
    pub(crate) start_waiting: Option<String>,
    /// Save and start went through: `start_requested_at` is set.
    pub(crate) start_requested: bool,
}

impl SavedBriefTask {
    pub(crate) fn of(task: &TaskSummary) -> Self {
        let raw = task.status.as_str().replace('_', " ");
        let mut chars = raw.chars();
        let status = chars
            .next()
            .map(|first| first.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
        Self {
            id: task.id,
            status,
            todo_readiness: task.todo_readiness.clone(),
            start_waiting: task.start_waiting.as_ref().map(|w| w.message.clone()),
            start_requested: task.start_requested_at.is_some(),
        }
    }
}

/// Where the latest submission of a proposal stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum BriefSubmitStatus {
    #[default]
    Idle,
    /// A request is on its way; `start` for Save and start.
    InFlight { start: bool },
    /// No answer: the draft may be saved. Only Retry (the same request) or Discard follow.
    Unreachable { start: bool, message: String },
    /// Hub's definitive refusal. Nothing changed, so the editor stays open.
    Refused(TaskSubmitError),
}

/// What [`crate::app::ConnMacApp`] tells the card about one proposal's submission.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BriefSubmissionView {
    pub(crate) saved: Option<SavedBriefTask>,
    pub(crate) status: BriefSubmitStatus,
    /// The sent draft names its source thread, so the saved card can open it.
    pub(crate) has_source: bool,
}

impl BriefSubmissionView {
    /// The editor is read-only: a request is out, went unanswered, or saved a task.
    pub(crate) fn locks_editor(&self) -> bool {
        self.saved.is_some()
            || matches!(
                self.status,
                BriefSubmitStatus::InFlight { .. } | BriefSubmitStatus::Unreachable { .. }
            )
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> bool {
        matches!(self.status, BriefSubmitStatus::InFlight { .. })
    }

    /// Save draft is offered: nothing saved yet and no request out or unanswered.
    fn offers_save(&self) -> bool {
        self.saved.is_none()
            && matches!(
                self.status,
                BriefSubmitStatus::Idle | BriefSubmitStatus::Refused(_)
            )
    }

    /// Save and start is offered: as Save draft, or a saved draft whose start was not asked.
    fn offers_start(&self) -> bool {
        match &self.saved {
            Some(saved) => {
                !saved.start_requested
                    && matches!(
                        self.status,
                        BriefSubmitStatus::Idle | BriefSubmitStatus::Refused(_)
                    )
            }
            None => self.offers_save(),
        }
    }
}

/// What a submission reads from the chat: the validated draft and the chat's environment.
#[derive(Clone, Debug)]
pub(crate) struct BriefSubmitInput {
    pub(crate) proposal: OrbitTaskBriefProposal,
    pub(crate) environment_id: Option<String>,
}

/// The guardrail kinds in the order an editor line may name them.
const GUARDRAIL_KINDS: [GuardrailKind; 4] = [
    GuardrailKind::Decided,
    GuardrailKind::MustHold,
    GuardrailKind::AcceptedLimit,
    GuardrailKind::OutOfScope,
];

/// The proposal's editable text, one list item per line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BriefFields {
    pub(crate) title: String,
    pub(crate) problem: String,
    pub(crate) expected_outcome: String,
    /// One guardrail per line: `Must hold: text`.
    pub(crate) guardrails: String,
    /// Empty: the brief has no `Proof` section.
    pub(crate) proof: String,
    pub(crate) excluded_changes: String,
}

impl BriefFields {
    /// The editor text of `proposal`.
    pub(crate) fn of(proposal: &OrbitTaskBriefProposal) -> Self {
        Self {
            title: proposal.title.clone(),
            problem: proposal.problem.join("\n"),
            expected_outcome: proposal.expected_outcome.join("\n"),
            guardrails: proposal
                .guardrails
                .iter()
                .map(|g| format!("{}: {}", g.kind.label(), g.text))
                .collect::<Vec<_>>()
                .join("\n"),
            proof: proposal.proof.as_deref().unwrap_or_default().join("\n"),
            excluded_changes: proposal.excluded_changes.join("\n"),
        }
    }
}

/// The non-blank lines of `text`, trimmed, without a leading list marker.
fn list_items(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .map(|line| {
            line.strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .unwrap_or(line)
                .trim()
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Reads guardrail lines (`Kind: text`); a line without a known kind is a field error.
fn guardrail_items(text: &str) -> Result<Vec<Guardrail>, Vec<FieldError>> {
    let mut guardrails = Vec::new();
    let mut errors = Vec::new();
    for (i, line) in list_items(text).into_iter().enumerate() {
        let parsed = GUARDRAIL_KINDS.iter().find_map(|kind| {
            let label = kind.label();
            let head = line.get(..label.len())?;
            let rest = line.get(label.len()..)?.trim_start().strip_prefix(':')?;
            head.eq_ignore_ascii_case(label).then(|| Guardrail {
                kind: *kind,
                text: rest.trim().to_owned(),
            })
        });
        match parsed {
            Some(guardrail) => guardrails.push(guardrail),
            None => errors.push(FieldError {
                field: format!("guardrails.{i}"),
                message: "must start with Decided:, Must hold:, Accepted limits: or Out of scope:"
                    .to_owned(),
            }),
        }
    }
    if errors.is_empty() {
        Ok(guardrails)
    } else {
        Err(errors)
    }
}

/// The proposal `fields` make of `original`, checked again by the contract with its readiness
/// recomputed. Identity, base, deliverables and subtasks stay as `original` has them.
pub(crate) fn revalidate(
    original: &OrbitTaskBriefProposal,
    fields: &BriefFields,
) -> Result<OrbitTaskBriefProposal, Vec<FieldError>> {
    let guardrails = guardrail_items(&fields.guardrails)?;
    let mut value = original.to_value();
    let Some(object) = value.as_object_mut() else {
        return Err(vec![FieldError {
            field: String::new(),
            message: "the proposal is not an object".to_owned(),
        }]);
    };
    // Leave readiness out so the contract computes it from the edited contents.
    object.remove("readiness");
    object.insert("title".into(), fields.title.trim().into());
    object.insert("problem".into(), list_items(&fields.problem).into());
    object.insert(
        "expected_outcome".into(),
        list_items(&fields.expected_outcome).into(),
    );
    object.insert(
        "guardrails".into(),
        serde_json::to_value(guardrails).unwrap_or_default(),
    );
    let proof = list_items(&fields.proof);
    if proof.is_empty() {
        object.remove("proof");
    } else {
        object.insert("proof".into(), proof.into());
    }
    object.insert(
        "excluded_changes".into(),
        list_items(&fields.excluded_changes).into(),
    );
    OrbitTaskBriefProposal::parse(&value).map_err(|invalid| invalid.errors)
}

/// Show the complete criterion in submission order, including the command's working directory.
fn objective_line(item: &ProposalObjective) -> String {
    let mut line = format!("{}. {} [{}]", item.position, item.title, item.id);
    if let Some(area) = &item.area {
        line.push_str(" · ");
        line.push_str(area);
    }
    if let Some(command) = &item.verify_command {
        line.push_str("\nRun in ");
        line.push_str(item.directory.as_deref().unwrap_or("."));
        line.push('\n');
        line.push_str(command);
    }
    if let Some(note) = &item.verify_note {
        line.push('\n');
        line.push_str(note);
    }
    line
}

/// One deliverable as one line of text.
fn deliverable_line(deliverable: &Deliverable) -> String {
    match deliverable {
        Deliverable::File {
            id,
            description,
            path,
            change,
        } => {
            let change = match change {
                FileChange::Created => "created",
                FileChange::Modified => "modified",
                FileChange::Any => "any change",
            };
            format!("File {id}: {description} ({path}, {change})")
        }
        Deliverable::Command {
            id,
            description,
            command,
            directory,
            ..
        } => format!("Command {id}: {description} (`{command}` in {directory})"),
        Deliverable::Review { id, description } => format!("Review {id}: {description}"),
    }
}

/// One proposed subtask, as the card lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubtaskView {
    /// `1. Title`.
    pub(crate) title: String,
    pub(crate) slice: String,
    pub(crate) deliverables: Vec<String>,
}

/// The ordered checklist, or the original criteria of a version-one proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProposedWork {
    Objectives(Vec<String>),
    Deliverables(Vec<String>),
    Subtasks(Vec<SubtaskView>),
}

/// Everything the card draws, built from the validated proposal and the edit alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BriefCardModel {
    pub(crate) project: String,
    pub(crate) repo: String,
    pub(crate) base_ref: String,
    pub(crate) base_commit: String,
    pub(crate) title: String,
    /// Hub's Markdown brief: the proposal's (or the valid draft's) `render_brief()`.
    pub(crate) brief: String,
    pub(crate) work: ProposedWork,
    pub(crate) readiness: Readiness,
    /// Why the edited text does not validate. The card then shows the last valid draft.
    pub(crate) errors: Vec<String>,
    /// An edit differs from the proposal.
    pub(crate) edited: bool,
    /// The editor is open.
    pub(crate) editing: bool,
    /// The chat is read-only: no Edit.
    pub(crate) read_only: bool,
    /// The submission [`crate::app::ConnMacApp`] pushed for this proposal.
    pub(crate) submission: BriefSubmissionView,
    /// The editor is read-only (see [`BriefSubmissionView::locks_editor`]).
    pub(crate) locked: bool,
    pub(crate) can_save_draft: bool,
    pub(crate) can_save_and_start: bool,
}

impl BriefCardModel {
    fn new(shown: &OrbitTaskBriefProposal) -> Self {
        let project = match &shown.project.name {
            Some(name) if !name.trim().is_empty() => {
                format!("{name} ({}, #{})", shown.project.slug, shown.project.id)
            }
            _ => format!("{} (#{})", shown.project.slug, shown.project.id),
        };
        let work = if !shown.objectives.is_empty() {
            ProposedWork::Objectives(
                shown
                    .submission_objectives()
                    .iter()
                    .map(objective_line)
                    .collect(),
            )
        } else if shown.subtasks.is_empty() {
            ProposedWork::Deliverables(shown.deliverables.iter().map(deliverable_line).collect())
        } else {
            ProposedWork::Subtasks(
                shown
                    .subtasks
                    .iter()
                    .enumerate()
                    .map(|(i, s)| SubtaskView {
                        title: format!("{}. {}", i + 1, s.title),
                        slice: s.slice.clone(),
                        deliverables: s.deliverables.iter().map(deliverable_line).collect(),
                    })
                    .collect(),
            )
        };
        Self {
            project,
            repo: shown.repo.clone(),
            base_ref: shown.base_ref.clone(),
            base_commit: shown.base_commit.clone(),
            title: shown.title.clone(),
            brief: shown.render_brief(),
            work,
            readiness: shown.readiness.clone(),
            errors: Vec::new(),
            edited: false,
            editing: false,
            read_only: false,
            submission: BriefSubmissionView::default(),
            locked: false,
            can_save_draft: false,
            can_save_and_start: false,
        }
    }

    /// Settles which submit actions the card offers, after the edit and submission are known.
    /// Never with local errors, missing required fields, a read-only chat or a request out.
    fn settle_actions(&mut self, required_ok: bool) {
        self.locked = self.submission.locks_editor();
        let replay = self.submission.saved.is_some();
        let local_ok = !self.read_only && (replay || (self.errors.is_empty() && required_ok));
        self.can_save_draft = local_ok && self.submission.offers_save();
        self.can_save_and_start = local_ok && self.submission.offers_start();
    }

    /// Every piece of text the card can show, for tests that check what reaches the preview.
    #[cfg(test)]
    pub(crate) fn texts(&self) -> Vec<String> {
        let mut out = vec![
            self.project.clone(),
            self.repo.clone(),
            self.base_ref.clone(),
            self.base_commit.clone(),
            self.title.clone(),
            self.brief.clone(),
        ];
        match &self.work {
            ProposedWork::Objectives(lines) | ProposedWork::Deliverables(lines) => {
                out.extend(lines.iter().cloned())
            }
            ProposedWork::Subtasks(subtasks) => {
                for s in subtasks {
                    out.push(s.title.clone());
                    out.push(s.slice.clone());
                    out.extend(s.deliverables.iter().cloned());
                }
            }
        }
        out.extend(self.readiness.issues.iter().map(|i| i.message.clone()));
        out.extend(self.errors.iter().cloned());
        out.extend(
            submission_lines(&self.submission)
                .into_iter()
                .map(|(_, t)| t),
        );
        out
    }
}

/// An open or kept edit of one proposal.
pub(super) struct BriefEdit {
    /// The proposal the edit began from. A different proposal under the same item drops it.
    original: OrbitTaskBriefProposal,
    open: bool,
    title: Entity<InputState>,
    problem: Entity<TextareaState>,
    expected_outcome: Entity<TextareaState>,
    guardrails: Entity<TextareaState>,
    proof: Entity<TextareaState>,
    excluded_changes: Entity<TextareaState>,
    /// The last valid draft; starts as the original.
    last_valid: OrbitTaskBriefProposal,
    errors: Vec<FieldError>,
    _subscriptions: Vec<Subscription>,
}

impl BriefEdit {
    fn fields(&self, cx: &App) -> BriefFields {
        BriefFields {
            title: self.title.read(cx).value().to_string(),
            problem: self.problem.read(cx).value().to_string(),
            expected_outcome: self.expected_outcome.read(cx).value().to_string(),
            guardrails: self.guardrails.read(cx).value().to_string(),
            proof: self.proof.read(cx).value().to_string(),
            excluded_changes: self.excluded_changes.read(cx).value().to_string(),
        }
    }

    fn fingerprint(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.open.hash(&mut hasher);
        self.last_valid.to_value().to_string().hash(&mut hasher);
        for error in &self.errors {
            error.field.hash(&mut hasher);
            error.message.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// Checks the edit `key` again whenever one of its fields changes.
fn on_change<S: 'static>(
    key: BriefKey,
) -> impl Fn(&mut ChatView, &Entity<S>, &InputEvent, &mut Window, &mut Context<'_, ChatView>) + 'static
{
    move |chat, _, event, _, cx| {
        if matches!(event, InputEvent::Change) {
            chat.revalidate_brief_edit(&key, cx);
        }
    }
}

fn field_error_text(error: &FieldError) -> String {
    if error.field.is_empty() {
        error.message.clone()
    } else {
        format!("{}: {}", error.field, error.message)
    }
}

impl ChatView {
    /// Takes the validated proposals of `thread`'s tool rows in `displayed`, drops edits whose
    /// proposal changed under them, and tells the row cache which rows show a card.
    pub(super) fn sync_brief_proposals(
        &mut self,
        thread: &ThreadState,
        displayed: &[TimelineEntry],
    ) {
        self.brief_proposals = displayed
            .iter()
            .filter_map(|entry| match entry {
                TimelineEntry::Tool { id, .. } => thread
                    .brief_proposal(id)
                    .map(|proposal| (id.clone(), proposal.clone())),
                _ => None,
            })
            .collect();
        let thread_id = thread.thread_id.as_str();
        let proposals = &self.brief_proposals;
        // An item outside the loaded window keeps its edit; a different proposal drops it.
        self.brief_edits.retain(|(thread, item), edit| {
            thread != thread_id || proposals.get(item).is_none_or(|p| *p == edit.original)
        });
        self.cache.set_brief_proposals(self.brief_fingerprints());
    }

    /// Forgets the open thread's proposals (edits of every thread stay until Cancel).
    pub(super) fn clear_brief_proposals(&mut self) {
        self.brief_proposals.clear();
        self.cache.set_brief_proposals(HashMap::new());
    }

    fn brief_key(&self, item: &str) -> Option<BriefKey> {
        Some((self.thread_id.clone()?, item.to_owned()))
    }

    fn brief_edit(&self, item: &str) -> Option<&BriefEdit> {
        self.brief_edits.get(&self.brief_key(item)?)
    }

    /// What each proposal card shows, as a fingerprint the row cache keys its item with.
    pub(super) fn brief_fingerprints(&self) -> HashMap<String, u64> {
        self.brief_proposals
            .iter()
            .map(|(id, proposal)| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                proposal.to_value().to_string().hash(&mut hasher);
                self.read_only.hash(&mut hasher);
                if let Some(edit) = self.brief_edit(id) {
                    edit.fingerprint().hash(&mut hasher);
                }
                if let Some(submission) = self.brief_submission(id) {
                    format!("{submission:?}").hash(&mut hasher);
                }
                (id.clone(), hasher.finish())
            })
            .collect()
    }

    /// Measures a proposal card again after its edit or the read-only state changed.
    fn refresh_brief_card(&mut self, cx: &mut Context<'_, Self>) {
        if self.cache.set_brief_proposals(self.brief_fingerprints()) {
            self.resync_timeline();
        }
        cx.notify();
    }

    /// What the card of proposal item `item` draws, or `None` when the thread holds no valid
    /// proposal for it.
    pub(crate) fn brief_card_model(&self, item: &str) -> Option<BriefCardModel> {
        let proposal = self.brief_proposals.get(item)?;
        let edit = self.brief_edit(item).filter(|e| &e.original == proposal);
        let shown = edit.map_or(proposal, |e| &e.last_valid);
        let mut model = BriefCardModel::new(shown);
        model.read_only = self.read_only;
        model.submission = self.brief_submission(item).cloned().unwrap_or_default();
        if let Some(edit) = edit {
            model.edited = edit.last_valid != *proposal || !edit.errors.is_empty();
            model.editing = edit.open && !self.read_only && !model.submission.locks_editor();
            model.errors = edit.errors.iter().map(field_error_text).collect();
        }
        let required_ok = draft_submission(shown, "", None).is_ok();
        model.settle_actions(required_ok);
        Some(model)
    }

    fn brief_submission(&self, item: &str) -> Option<&BriefSubmissionView> {
        self.brief_submissions.get(&self.brief_key(item)?)
    }

    /// The submission of `item` locks its editor.
    fn brief_locked(&self, item: &str) -> bool {
        self.brief_submission(item)
            .is_some_and(BriefSubmissionView::locks_editor)
    }

    /// Takes every proposal submission [`crate::app::ConnMacApp`] holds for the active account,
    /// by thread and item. A card whose submission locks it closes its editor.
    pub(crate) fn set_brief_submissions(
        &mut self,
        submissions: HashMap<BriefKey, BriefSubmissionView>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.brief_submissions == submissions {
            return;
        }
        for (key, submission) in &submissions {
            if submission.locks_editor()
                && let Some(edit) = self.brief_edits.get_mut(key)
            {
                edit.open = false;
            }
        }
        self.brief_submissions = submissions;
        self.refresh_brief_card(cx);
    }

    /// What a submission of `item` in `thread_id` sends: the validated draft the card shows.
    /// Refused in a read-only chat, for another thread than the open one, and while the edit
    /// does not validate, so an invalid edit never goes out as its last valid draft.
    pub(crate) fn brief_submit_input(
        &self,
        thread_id: &str,
        item: &str,
    ) -> Result<BriefSubmitInput, String> {
        if self.read_only {
            return Err("A read-only chat cannot submit a brief.".to_owned());
        }
        if self.thread_id.as_deref() != Some(thread_id) {
            return Err("The proposal's thread is no longer open.".to_owned());
        }
        let proposal = self
            .brief_proposals
            .get(item)
            .ok_or_else(|| "The thread holds no valid proposal for this card.".to_owned())?;
        let edit = self.brief_edit(item).filter(|e| &e.original == proposal);
        if let Some(edit) = edit
            && !edit.errors.is_empty()
        {
            return Err("Fix the brief's errors before saving it.".to_owned());
        }
        Ok(BriefSubmitInput {
            proposal: edit.map_or(proposal, |e| &e.last_valid).clone(),
            environment_id: self.server_config.environment_id().map(str::to_owned),
        })
    }

    /// Opens the editor on `item`, keeping a previous edit's text.
    pub(crate) fn start_brief_edit(
        &mut self,
        item: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.read_only || self.brief_locked(item) {
            return;
        }
        let Some(key) = self.brief_key(item) else {
            return;
        };
        if let Some(edit) = self.brief_edits.get_mut(&key) {
            edit.open = true;
            self.refresh_brief_card(cx);
            return;
        }
        let Some(original) = self.brief_proposals.get(item).cloned() else {
            return;
        };
        let fields = BriefFields::of(&original);
        let input = |text: String, window: &mut Window, cx: &mut Context<'_, Self>| {
            cx.new(|cx| InputState::new(window, cx).default_value(text))
        };
        let area = |text: String, window: &mut Window, cx: &mut Context<'_, Self>| {
            cx.new(|cx| {
                TextareaState::new(window, cx)
                    .default_value(text)
                    .auto_grow(2, 10)
            })
        };
        let title = input(fields.title, window, cx);
        let problem = area(fields.problem, window, cx);
        let expected_outcome = area(fields.expected_outcome, window, cx);
        let guardrails = area(fields.guardrails, window, cx);
        let proof = area(fields.proof, window, cx);
        let excluded_changes = area(fields.excluded_changes, window, cx);
        let mut subscriptions = vec![cx.subscribe_in(&title, window, on_change(key.clone()))];
        for area in [
            &problem,
            &expected_outcome,
            &guardrails,
            &proof,
            &excluded_changes,
        ] {
            subscriptions.push(cx.subscribe_in(area, window, on_change(key.clone())));
        }
        title.update(cx, |state, cx| state.focus(window, cx));
        self.brief_edits.insert(
            key,
            BriefEdit {
                last_valid: original.clone(),
                original,
                open: true,
                title,
                problem,
                expected_outcome,
                guardrails,
                proof,
                excluded_changes,
                errors: Vec::new(),
                _subscriptions: subscriptions,
            },
        );
        self.refresh_brief_card(cx);
    }

    /// Checks the edited text again and keeps the draft when it validates.
    fn revalidate_brief_edit(&mut self, key: &BriefKey, cx: &mut Context<'_, Self>) {
        let Some(edit) = self.brief_edits.get(key) else {
            return;
        };
        let result = revalidate(&edit.original, &edit.fields(cx));
        let Some(edit) = self.brief_edits.get_mut(key) else {
            return;
        };
        match result {
            Ok(draft) => {
                edit.last_valid = draft;
                edit.errors.clear();
            }
            Err(errors) => edit.errors = errors,
        }
        self.refresh_brief_card(cx);
    }

    /// Done: closes the editor and keeps the edited preview in memory.
    pub(super) fn close_brief_edit(&mut self, item: &str, cx: &mut Context<'_, Self>) {
        if let Some(key) = self.brief_key(item)
            && let Some(edit) = self.brief_edits.get_mut(&key)
        {
            edit.open = false;
            self.refresh_brief_card(cx);
        }
    }

    /// Cancel: drops every edit of `item`; the proposal shows as it was proposed.
    pub(crate) fn cancel_brief_edit(&mut self, item: &str, cx: &mut Context<'_, Self>) {
        // A locked card shows exactly the draft that was sent; its edit stays.
        if self.brief_locked(item) {
            return;
        }
        if let Some(key) = self.brief_key(item)
            && self.brief_edits.remove(&key).is_some()
        {
            self.refresh_brief_card(cx);
        }
    }

    /// Test hook: types `text` over field `field` of the open edit of `item`.
    #[cfg(test)]
    pub(crate) fn set_brief_field_for_test(
        &mut self,
        item: &str,
        field: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(key) = self.brief_key(item) else {
            panic!("no open thread");
        };
        let Some(edit) = self.brief_edits.get(&key) else {
            panic!("no edit of {item}");
        };
        let text = text.to_owned();
        match field {
            "title" => {
                let input = edit.title.clone();
                input.update(cx, |s, cx| s.set_value(text, window, cx));
            }
            other => {
                let area = match other {
                    "problem" => edit.problem.clone(),
                    "expected_outcome" => edit.expected_outcome.clone(),
                    "guardrails" => edit.guardrails.clone(),
                    "proof" => edit.proof.clone(),
                    "excluded_changes" => edit.excluded_changes.clone(),
                    _ => panic!("no field {other}"),
                };
                area.update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        // `set_value` may not emit a change event; check the draft either way.
        self.revalidate_brief_edit(&key, cx);
    }

    /// Test hook: scrolls the timeline so the card of `item` starts at its top.
    #[cfg(test)]
    pub(crate) fn reveal_brief_for_test(&mut self, item: &str, cx: &mut Context<'_, Self>) {
        if let Some(item_ix) = self.cache.find_item_index_for_id(item) {
            self.set_scroll_top_for_test(
                gpui_kit::ListOffset {
                    item_ix,
                    offset_in_item: px(0.0),
                },
                cx,
            );
        }
    }

    /// The card of a [`super::cache::VirtualItem::BriefProposal`] row.
    pub(super) fn render_brief_proposal_card(
        &self,
        item: &str,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(model) = self.brief_card_model(item) else {
            return div().into_any_element();
        };
        let tokens = &self.tokens;
        let colors = card_colors(tokens, CardFace::Tinted);
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let ready_color = if model.readiness.ready {
            hsla(tokens.success)
        } else {
            hsla(tokens.warning)
        };
        let readiness_label = if model.readiness.ready {
            "Ready for todo".to_owned()
        } else {
            match model.readiness.issues.len() {
                1 => "Not ready · 1 issue".to_owned(),
                n => format!("Not ready · {n} issues"),
            }
        };
        let mut meta = format!("Brief proposal · {}", model.repo);
        if model.edited {
            meta.push_str(" · Edited");
        }

        let small = |text: String, color| {
            div()
                .text_size(px(12.0))
                .line_height(px(CARD_META_LINE_PX))
                .text_color(color)
                .child(text)
        };
        let field_row = |id: &str, label: &str, value: AnyElement| {
            div()
                .id(SharedString::from(format!("brief-{item}-{id}")))
                .a11y_group(format!("chat.brief.{item}.{id}"), label.to_owned())
                .flex()
                .flex_row()
                .gap(px(8.0))
                .min_w_0()
                .child(
                    div()
                        .w(px(96.0))
                        .flex_none()
                        .text_size(px(12.0))
                        .line_height(px(CARD_LINE_PX))
                        .text_color(muted)
                        .child(label.to_owned()),
                )
                .child(div().flex_1().min_w_0().child(value))
                .test_support()
        };
        let text = |value: String| {
            div()
                .text_size(px(CARD_TEXT_PX))
                .line_height(px(CARD_LINE_PX))
                .text_color(fg)
                .child(value)
                .into_any_element()
        };

        let mut header = card_header(!model.read_only)
            .child(icons::icon(CHECKLIST, 16.0, muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(CARD_TEXT_PX))
                    .line_height(px(CARD_META_LINE_PX))
                    .text_color(muted)
                    .child(meta),
            )
            .child(
                div()
                    .id(SharedString::from(format!("brief-{item}-readiness")))
                    .a11y_group(
                        format!("chat.brief.{item}.readiness"),
                        readiness_label.clone(),
                    )
                    .flex_none()
                    .text_size(px(12.0))
                    .line_height(px(CARD_META_LINE_PX))
                    .text_color(ready_color)
                    .child(readiness_label)
                    .test_support(),
            );
        // The actions sit in the header, so they stay in reach however tall the brief grows.
        if !model.read_only && !model.locked {
            header = header.child(self.render_brief_actions(item, &model, cx));
        }
        if let Some(buttons) = self.render_brief_submit_buttons(item, &model, cx) {
            header = header.child(buttons);
        }

        let mut body = card_body(colors).flex().flex_col().gap(px(8.0));
        body = body.child(
            div()
                .id(SharedString::from(format!("brief-{item}-title")))
                .a11y_group(format!("chat.brief.{item}.title"), model.title.clone())
                .text_size(px(CARD_TEXT_PX))
                .line_height(px(CARD_LINE_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child(model.title.clone())
                .test_support(),
        );
        if let Some(lines) = self.render_brief_submission_lines(item, &model) {
            body = body.child(lines);
        }
        body = body
            .child(field_row("project", "Project", text(model.project.clone())))
            .child(field_row("repo", "Repository", text(model.repo.clone())))
            .child(field_row(
                "base",
                "Confirmed base",
                div()
                    .flex()
                    .flex_col()
                    .child(text(model.base_ref.clone()))
                    .child(
                        div()
                            .id(SharedString::from(format!("brief-{item}-base-commit")))
                            .a11y_group(
                                format!("chat.brief.{item}.base-commit"),
                                format!("Base commit {}", model.base_commit),
                            )
                            .font_family(MONO_FONT)
                            .text_size(px(12.0))
                            .line_height(px(CARD_LINE_PX))
                            .text_color(fg)
                            .child(model.base_commit.clone())
                            .test_support(),
                    )
                    .child(small(
                        "Kept as confirmed: a branch that moves later never replaces it."
                            .to_owned(),
                        muted,
                    ))
                    .into_any_element(),
            ));

        if let Some(edit) = self.brief_edit(item).filter(|_| model.editing) {
            body = body.child(self.render_brief_editor(item, edit, cx));
        }

        let mut options = self.markdown_options(cx);
        options.prose = Some(markdown::ProseStyle {
            color: prose_foreground(tokens),
            size: Some((CARD_TEXT_PX, CARD_LINE_PX)),
        });
        body = body.child(
            div()
                .id(SharedString::from(format!("brief-{item}-preview")))
                .a11y_group(format!("chat.brief.{item}.preview"), "Brief preview")
                .w_full()
                .min_w_0()
                .child(markdown::render_markdown(
                    &format!("brief-{item}"),
                    &model.brief,
                    tokens,
                    &options,
                ))
                .test_support(),
        );

        let mut work = div()
            .id(SharedString::from(format!("brief-{item}-work")))
            .flex()
            .flex_col()
            .gap(px(4.0));
        match &model.work {
            ProposedWork::Objectives(lines) => {
                work = work
                    .a11y_group(
                        format!("chat.brief.{item}.objectives"),
                        format!("Objectives, {}", lines.len()),
                    )
                    .child(small("Objectives".to_owned(), muted));
                for line in lines {
                    work = work.child(text(line.clone()));
                }
            }
            ProposedWork::Deliverables(lines) => {
                work = work
                    .a11y_group(
                        format!("chat.brief.{item}.deliverables"),
                        format!("Deliverables, {}", lines.len()),
                    )
                    .child(small("Deliverables".to_owned(), muted));
                for line in lines {
                    work = work.child(text(format!("• {line}")));
                }
            }
            ProposedWork::Subtasks(subtasks) => {
                work = work
                    .a11y_group(
                        format!("chat.brief.{item}.subtasks"),
                        format!("Subtasks, {}", subtasks.len()),
                    )
                    .child(small("Subtasks".to_owned(), muted));
                for subtask in subtasks {
                    work = work.child(
                        div()
                            .text_size(px(CARD_TEXT_PX))
                            .line_height(px(CARD_LINE_PX))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(subtask.title.clone()),
                    );
                    if !subtask.slice.is_empty() {
                        work = work.child(small(subtask.slice.clone(), muted));
                    }
                    for line in &subtask.deliverables {
                        work = work.child(text(format!("• {line}")));
                    }
                }
            }
        }
        body = body.child(work.test_support());

        if !model.readiness.issues.is_empty() {
            let mut issues = div()
                .id(SharedString::from(format!("brief-{item}-issues")))
                .a11y_group(format!("chat.brief.{item}.issues"), "Readiness issues")
                .flex()
                .flex_col()
                .gap(px(2.0));
            for issue in &model.readiness.issues {
                issues = issues.child(small(
                    format!("{}: {}", issue.code, issue.message),
                    ready_color,
                ));
            }
            body = body.child(issues.test_support());
        }
        if !model.errors.is_empty() {
            let destructive = hsla(tokens.destructive);
            let mut errors = div()
                .id(SharedString::from(format!("brief-{item}-errors")))
                .a11y_group(
                    format!("chat.brief.{item}.errors"),
                    "The edit does not validate; the preview shows the last valid draft",
                )
                .flex()
                .flex_col()
                .gap(px(2.0));
            for error in &model.errors {
                errors = errors.child(small(error.clone(), destructive));
            }
            body = body.child(errors.test_support());
        }

        card_shell(colors)
            .id(SharedString::from(format!("brief-proposal-{item}")))
            .a11y_group(
                format!("chat.brief.{item}"),
                format!("Brief proposal, {}", model.title),
            )
            .child(header)
            .child(body)
            .test_support()
            .into_any_element()
    }

    fn render_brief_editor(
        &self,
        item: &str,
        edit: &BriefEdit,
        _cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let muted = hsla(self.tokens.muted_foreground);
        let border = hsla_alpha(self.tokens.shell_divider, 0.9);
        let label = |text: &str| {
            div()
                .text_size(px(12.0))
                .line_height(px(CARD_META_LINE_PX))
                .text_color(muted)
                .child(text.to_owned())
        };
        let frame = || {
            div()
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .px(px(4.0))
                .text_size(px(CARD_TEXT_PX))
        };
        let area = |id: &str, title: &str, state: &Entity<TextareaState>| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(label(title))
                .child(
                    frame().child(
                        Textarea::new(state)
                            .appearance(false)
                            .accessibility_id(format!("chat.brief.{item}.edit.{id}"))
                            .aria_label(title.to_owned()),
                    ),
                )
        };
        div()
            .id(SharedString::from(format!("brief-{item}-editor")))
            .a11y_group(format!("chat.brief.{item}.editor"), "Brief editor")
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(label("Title"))
                    .child(
                        frame().child(
                            Input::new(&edit.title)
                                .appearance(false)
                                .accessibility_id(format!("chat.brief.{item}.edit.title"))
                                .aria_label("Title"),
                        ),
                    ),
            )
            .child(area("problem", "Problem, one item per line", &edit.problem))
            .child(area(
                "expected-outcome",
                "Expected outcome, one item per line",
                &edit.expected_outcome,
            ))
            .child(area(
                "guardrails",
                "Guardrails, one per line: Decided:, Must hold:, Accepted limits: or Out of scope:",
                &edit.guardrails,
            ))
            .child(area(
                "proof",
                "Proof (optional), one step per line",
                &edit.proof,
            ))
            .child(area(
                "excluded-changes",
                "Excluded changes (optional), one per line",
                &edit.excluded_changes,
            ))
            .test_support()
            .into_any_element()
    }

    fn render_brief_actions(
        &self,
        item: &str,
        model: &BriefCardModel,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let fg = hsla(self.tokens.foreground);
        let muted = hsla(self.tokens.muted_foreground);
        let hover = hsla_alpha(self.tokens.foreground, 0.06);
        let button = |id: &str, label: &str| {
            div()
                .id(SharedString::from(format!("brief-{item}-{id}")))
                .a11y_button(format!("chat.brief.{item}.{id}"), label.to_owned())
                .px(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .line_height(px(24.0))
                .text_color(muted)
                .hover(move |s| s.bg(hover).text_color(fg))
                .child(label.to_owned())
        };
        let mut row = div().flex().flex_row().flex_none().gap(px(2.0));
        let id = item.to_owned();
        if model.editing {
            let done = id.clone();
            row = row
                .child(
                    button("cancel", "Cancel editing brief")
                        .on_click(
                            cx.listener(move |chat, _, _, cx| chat.cancel_brief_edit(&id, cx)),
                        )
                        .test_support(),
                )
                .child(
                    button("done", "Done editing brief")
                        .on_click(
                            cx.listener(move |chat, _, _, cx| chat.close_brief_edit(&done, cx)),
                        )
                        .test_support(),
                );
        } else {
            if model.edited {
                let cancel = id.clone();
                row = row.child(
                    button("discard", "Discard brief edits")
                        .on_click(
                            cx.listener(move |chat, _, _, cx| chat.cancel_brief_edit(&cancel, cx)),
                        )
                        .test_support(),
                );
            }
            row = row.child(
                button("edit", "Edit brief")
                    .on_click(cx.listener(move |chat, _, window, cx| {
                        chat.start_brief_edit(&id, window, cx)
                    }))
                    .test_support(),
            );
        }
        row.into_any_element()
    }

    /// Where Save draft or Save and start stands, or `None` before either was used.
    fn render_brief_submission_lines(
        &self,
        item: &str,
        model: &BriefCardModel,
    ) -> Option<AnyElement> {
        let tokens = &self.tokens;
        let muted = hsla(tokens.muted_foreground);
        let lines = submission_lines(&model.submission);
        if lines.is_empty() {
            return None;
        }
        let mut section = div()
            .id(SharedString::from(format!("brief-{item}-submission")))
            .a11y_group(format!("chat.brief.{item}.submission"), "Brief submission")
            .flex()
            .flex_col()
            .gap(px(4.0));
        for (i, (tone, line)) in lines.into_iter().enumerate() {
            let color = match tone {
                Tone::Muted => muted,
                Tone::Success => hsla(tokens.success),
                Tone::Warning => hsla(tokens.warning),
                Tone::Destructive => hsla(tokens.destructive),
            };
            section = section.child(
                div()
                    .id(SharedString::from(format!("brief-{item}-submission-{i}")))
                    .a11y_group(format!("chat.brief.{item}.submission.{i}"), line.clone())
                    .text_size(px(12.0))
                    .line_height(px(CARD_META_LINE_PX))
                    .text_color(color)
                    .child(line)
                    .test_support(),
            );
        }
        Some(section.test_support().into_any_element())
    }

    /// Save draft, Save and start, Retry, Discard and start over and the task links, in the
    /// header. None in a read-only chat.
    fn render_brief_submit_buttons(
        &self,
        item: &str,
        model: &BriefCardModel,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let thread_id = self.thread_id.clone().filter(|_| !model.read_only)?;
        let tokens = &self.tokens;
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let hover = hsla_alpha(tokens.foreground, 0.06);
        let border = hsla_alpha(tokens.shell_divider, 0.9);
        let submission = &model.submission;

        let button = |id: &str, label: &str, enabled: bool| {
            let el = div()
                .id(SharedString::from(format!("brief-{item}-{id}")))
                .a11y_button(format!("chat.brief.{item}.{id}"), label.to_owned())
                .px(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(border)
                .text_size(px(12.0))
                .line_height(px(24.0))
                .child(label.to_owned());
            if enabled {
                el.cursor_pointer()
                    .text_color(fg)
                    .hover(move |s| s.bg(hover))
            } else {
                el.text_color(muted).opacity(0.5)
            }
        };
        let submit = |start: bool| {
            let event = ChatEvent::SubmitBrief {
                thread_id: thread_id.clone(),
                item: item.to_owned(),
                start,
            };
            cx.listener(move |_, _, _, cx| cx.emit(event.clone()))
        };
        let mut row = div().flex().flex_row().flex_none().gap(px(4.0));
        let push = |row: gpui_kit::Div, el: gpui_kit::Stateful<gpui_kit::Div>| {
            row.child(el.test_support())
        };
        match &submission.status {
            BriefSubmitStatus::Unreachable { start, .. } => {
                row = push(row, button("retry", "Retry", true).on_click(submit(*start)));
                if submission.saved.is_none() {
                    row = push(
                        row,
                        self.discard_submission_button(item, &thread_id, &button, cx),
                    );
                }
            }
            status => {
                if submission.saved.is_none() {
                    let save = button("save-draft", "Save draft", model.can_save_draft);
                    row = push(
                        row,
                        if model.can_save_draft {
                            save.on_click(submit(false))
                        } else {
                            save
                        },
                    );
                }
                if !submission
                    .saved
                    .as_ref()
                    .is_some_and(|saved| saved.start_requested)
                {
                    let start =
                        button("save-and-start", "Save and start", model.can_save_and_start);
                    row = push(
                        row,
                        if model.can_save_and_start {
                            start.on_click(submit(true))
                        } else {
                            start
                        },
                    );
                }
                if let BriefSubmitStatus::Refused(TaskSubmitError::SubmissionConflict {
                    task_id,
                    ..
                }) = status
                    && submission.saved.is_none()
                {
                    if let Some(task_id) = task_id.and_then(|id| i64::try_from(id).ok()) {
                        row = push(
                            row,
                            button("open-existing-task", "Open existing task", true).on_click(
                                cx.listener(move |_, _, _, cx| {
                                    cx.emit(ChatEvent::OpenTask { task_id })
                                }),
                            ),
                        );
                    }
                    row = push(
                        row,
                        self.discard_submission_button(item, &thread_id, &button, cx),
                    );
                }
            }
        }
        if let Some(saved) = &submission.saved {
            let task_id = saved.id;
            row = push(
                row,
                button("open-task", "Open task", true).on_click(
                    cx.listener(move |_, _, _, cx| cx.emit(ChatEvent::OpenTask { task_id })),
                ),
            );
            if submission.has_source {
                let event = ChatEvent::OpenBriefSource {
                    thread_id: thread_id.clone(),
                    item: item.to_owned(),
                };
                row = push(
                    row,
                    button("open-source", "Open source thread", true)
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(event.clone()))),
                );
            }
        }
        Some(row.into_any_element())
    }

    fn discard_submission_button<B>(
        &self,
        item: &str,
        thread_id: &str,
        button: &B,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div>
    where
        B: Fn(&str, &str, bool) -> gpui_kit::Stateful<gpui_kit::Div>,
    {
        let event = ChatEvent::DiscardBriefSubmission {
            thread_id: thread_id.to_owned(),
            item: item.to_owned(),
        };
        button("discard-submission", "Discard and start over", true)
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(event.clone())))
    }
}

/// How a submission line reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Muted,
    Success,
    Warning,
    Destructive,
}

/// The lines the submission section shows, in order. Hub's todo readiness is labelled as Hub's,
/// apart from the editor's own errors.
pub(crate) fn submission_lines(view: &BriefSubmissionView) -> Vec<(Tone, String)> {
    let mut lines = Vec::new();
    if let Some(saved) = &view.saved {
        lines.push((
            Tone::Success,
            format!("Saved as #{} · {}", saved.id, saved.status),
        ));
        if saved.start_requested {
            lines.push((Tone::Success, "Start requested".to_owned()));
        }
        match &saved.todo_readiness {
            Some(readiness) if readiness.ready => {
                lines.push((Tone::Success, "Hub: ready for todo".to_owned()));
            }
            Some(readiness) => {
                let count = match readiness.issues.len() {
                    1 => "1 issue".to_owned(),
                    n => format!("{n} issues"),
                };
                lines.push((Tone::Warning, format!("Hub: not ready for todo · {count}")));
                for issue in &readiness.issues {
                    lines.push((
                        Tone::Warning,
                        format!("Hub {}: {}", issue.code, issue.message),
                    ));
                }
            }
            None => {}
        }
        if let Some(waiting) = &saved.start_waiting {
            lines.push((Tone::Muted, format!("Start waiting: {waiting}")));
        }
    }
    match &view.status {
        BriefSubmitStatus::Idle => {}
        BriefSubmitStatus::InFlight { start } => lines.push((
            Tone::Muted,
            if *start {
                "Saving and starting…"
            } else {
                "Saving draft…"
            }
            .to_owned(),
        )),
        BriefSubmitStatus::Unreachable { message, .. } => {
            lines.push((Tone::Warning, format!("No answer from Orbit: {message}")));
            lines.push((
                Tone::Warning,
                "The draft may already be saved. Retry sends the same request, which never makes a second task."
                    .to_owned(),
            ));
            if view.saved.is_none() {
                lines.push((
                    Tone::Destructive,
                    "Discard and start over sends a new request: the earlier one may already have created a Backlog task."
                        .to_owned(),
                ));
            }
        }
        BriefSubmitStatus::Refused(error) => lines.extend(refusal_lines(error)),
    }
    lines
}

fn refusal_lines(error: &TaskSubmitError) -> Vec<(Tone, String)> {
    let bad = |text: String| (Tone::Destructive, text);
    match error {
        TaskSubmitError::SubmissionConflict { task_id, message } => {
            let mut lines = vec![bad(match task_id {
                Some(id) => format!("{message} Existing task #{id}."),
                None => message.clone(),
            })];
            lines.push((
                Tone::Muted,
                "This draft keeps its submission id: open the existing task, or discard and start over."
                    .to_owned(),
            ));
            lines
        }
        TaskSubmitError::Validation { fields, .. } if !fields.is_empty() => {
            let mut lines = vec![bad("Orbit refused the draft:".to_owned())];
            lines.extend(fields.iter().map(|(f, m)| bad(format!("{f}: {m}"))));
            lines
        }
        TaskSubmitError::Validation { message, .. } => {
            vec![bad(format!("Orbit refused the draft: {message}"))]
        }
        TaskSubmitError::RepositoryMismatch { message } => vec![bad(message.clone())],
        TaskSubmitError::Forbidden { code, message } => vec![bad(format!("{message} ({code})"))],
        TaskSubmitError::Rejected {
            status,
            code,
            message,
        } => vec![bad(match (status, code) {
            (0, _) => message.clone(),
            (status, Some(code)) => format!("{message} ({status} {code})"),
            (status, None) => format!("{message} ({status})"),
        })],
        TaskSubmitError::Unreachable { message } => vec![bad(message.clone())],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn proposal() -> OrbitTaskBriefProposal {
        OrbitTaskBriefProposal::parse(&json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": "adc09b33a9de0c95ed4b6efb506a56494ee1a947",
            "title": "Restart reconstruction",
            "problem": ["Proposals vanish on restart."],
            "expected_outcome": ["The feed rebuilds them."],
            "guardrails": [{"kind": "must_hold", "text": "Never a task."}],
            "deliverables": [{"type": "command", "id": "tests", "description": "Tests pass",
                "command": "cargo test", "directory": "."}],
        }))
        .expect("valid proposal")
    }

    #[test]
    fn brief_proposal_fields_round_trip_without_change() {
        let original = proposal();
        let draft = revalidate(&original, &BriefFields::of(&original)).expect("valid draft");
        assert_eq!(draft, original);
        assert!(draft.readiness.ready);
    }

    #[test]
    fn brief_proposal_revalidation_recomputes_readiness_and_keeps_the_base() {
        let original = proposal();
        let mut fields = BriefFields::of(&original);
        fields.problem = "- First\n\n* Second\n".to_owned();
        fields.guardrails = "must hold: Never a task.\nOut of scope:Hub".to_owned();
        let draft = revalidate(&original, &fields).expect("valid draft");
        assert_eq!(draft.problem, ["First", "Second"]);
        assert_eq!(draft.guardrails[1].kind, GuardrailKind::OutOfScope);
        assert_eq!(draft.guardrails[1].text, "Hub");
        assert_eq!(draft.base_commit, original.base_commit);
        assert_eq!(draft.base_ref, original.base_ref);

        fields.problem.clear();
        let draft = revalidate(&original, &fields).expect("still a valid proposal");
        assert!(!draft.readiness.ready, "an empty Problem is not ready");
        assert!(
            draft
                .readiness
                .issues
                .iter()
                .any(|i| i.message.contains("Problem"))
        );

        fields.proof = "Open the app".to_owned();
        assert_eq!(
            revalidate(&original, &fields).expect("valid").proof,
            Some(vec!["Open the app".to_owned()])
        );
    }

    #[test]
    fn brief_proposal_revalidation_refuses_malformed_edits() {
        let original = proposal();
        let mut fields = BriefFields::of(&original);
        fields.guardrails = "Never a task.".to_owned();
        let errors = revalidate(&original, &fields).expect_err("no kind");
        assert_eq!(errors[0].field, "guardrails.0");

        let mut fields = BriefFields::of(&original);
        fields.title = "x".repeat(400);
        let errors = revalidate(&original, &fields).expect_err("title over Hub's limit");
        assert!(errors.iter().any(|e| e.field == "title"), "{errors:?}");
    }

    #[test]
    fn brief_proposal_model_shows_the_confirmed_identity_and_rendered_brief() {
        let original = proposal();
        let model = BriefCardModel::new(&original);
        assert_eq!(model.project, "Orbit (orbit, #78)");
        assert_eq!(model.base_commit.len(), 40);
        assert_eq!(model.brief, original.render_brief());
        assert_eq!(
            model.work,
            ProposedWork::Deliverables(vec![
                "Command tests: Tests pass (`cargo test` in .)".to_owned()
            ])
        );
    }

    const ID: &str = "0b6f6c4e-3f1a-4a5e-9d63-2f4b1c0d9e7a";

    #[test]
    fn brief_proposal_draft_carries_only_accepted_fields() {
        let original = proposal();
        let mut fields = BriefFields::of(&original);
        fields.title = "  Rebuild proposals  ".to_owned();
        let edited = revalidate(&original, &fields).expect("valid");
        let link = source_link(Some("env-main"), "thread-1");
        let draft = draft_submission(&edited, ID, link.clone()).expect("draft");
        assert_eq!(
            draft.project_id, 78,
            "from the proposal's Project id, not the label"
        );
        assert_eq!(draft.title, "Rebuild proposals");
        assert_eq!(draft.brief, edited.render_brief());
        assert_eq!(draft.status.as_deref(), Some("backlog"));
        assert_eq!(draft.submission_id.as_deref(), Some(ID));
        assert_eq!(draft.repo.as_deref(), Some("hardimpactdev/orbit"));
        assert_eq!(draft.base_ref.as_deref(), Some("main"));
        assert_eq!(
            draft.base_commit.as_deref(),
            Some(original.base_commit.as_str())
        );
        assert_eq!(draft.excluded_changes, Some(Vec::new()));
        assert_eq!(draft.source_link, link);
        assert_eq!((draft.issue, draft.mode, draft.runner), (None, None, None));
    }

    #[test]
    fn brief_proposal_draft_refuses_a_missing_project_id() {
        let mut original = proposal();
        original.project.id = 0;
        let errors = draft_submission(&original, ID, None).expect_err("no Project");
        assert!(errors[0].starts_with("project_id"), "{errors:?}");
        original.project.id = -4;
        assert!(draft_submission(&original, ID, None).is_err());
    }

    #[test]
    fn brief_proposal_source_link_is_bounded_and_needs_an_environment() {
        assert_eq!(source_link(None, "thread-1"), None);
        assert_eq!(source_link(Some(""), "thread-1"), None);
        assert_eq!(
            source_link(Some("env-main"), "thread-1").as_deref(),
            Some("conn://thread/env-main/thread-1")
        );
        assert_eq!(source_link(Some("env main"), "thread-1"), None);
        assert_eq!(source_link(Some("env-main"), "thread?x=1"), None);
        assert_eq!(source_link(Some("env-main"), &"t".repeat(200)), None);
        let fits = "t".repeat(200 - "conn://thread/e/".len());
        assert!(source_link(Some("e"), &fits).is_some());
    }

    fn summary(start_requested: bool, ready: bool) -> TaskSummary {
        serde_json::from_value(json!({
            "id": 812, "title": "Restart reconstruction", "status": "backlog",
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "todo_readiness": {"ready": ready, "issues": if ready { json!([]) } else {
                json!([{"code": "brief.proof", "message": "Add a Proof step."}]) }},
            "start_waiting": {"code": "vm.queue", "message": "Waiting for a VM"},
            "start_requested_at": if start_requested { json!("2026-12-19T10:00:00Z") } else { json!(null) },
        }))
        .expect("task summary")
    }

    #[test]
    fn brief_proposal_saved_task_shows_hub_readiness_and_start() {
        let saved = SavedBriefTask::of(&summary(true, false));
        assert_eq!(saved.id, 812);
        assert_eq!(saved.status, "Backlog");
        assert!(saved.start_requested);
        let view = BriefSubmissionView {
            saved: Some(saved),
            ..BriefSubmissionView::default()
        };
        let lines: Vec<String> = submission_lines(&view)
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert_eq!(lines[0], "Saved as #812 · Backlog");
        assert!(lines.contains(&"Start requested".to_owned()));
        assert!(lines.contains(&"Hub: not ready for todo · 1 issue".to_owned()));
        assert!(lines.contains(&"Hub brief.proof: Add a Proof step.".to_owned()));
        assert!(lines.contains(&"Start waiting: Waiting for a VM".to_owned()));
        assert!(view.locks_editor());
        assert!(
            !view.offers_save() && !view.offers_start(),
            "start was asked: complete"
        );
    }

    #[test]
    fn brief_proposal_submission_gates_its_actions() {
        let original = proposal();
        let model = |view: BriefSubmissionView, errors: Vec<String>, read_only: bool| {
            let mut model = BriefCardModel::new(&original);
            model.submission = view;
            model.errors = errors;
            model.read_only = read_only;
            model.settle_actions(true);
            model
        };
        let idle = model(BriefSubmissionView::default(), Vec::new(), false);
        assert!(idle.can_save_draft && idle.can_save_and_start && !idle.locked);

        let invalid = model(
            BriefSubmissionView::default(),
            vec!["title: x".into()],
            false,
        );
        assert!(!invalid.can_save_draft && !invalid.can_save_and_start);
        let read_only = model(BriefSubmissionView::default(), Vec::new(), true);
        assert!(!read_only.can_save_draft && !read_only.can_save_and_start);
        let mut missing = BriefCardModel::new(&original);
        missing.settle_actions(false);
        assert!(!missing.can_save_draft, "required fields missing");

        let in_flight = model(
            BriefSubmissionView {
                status: BriefSubmitStatus::InFlight { start: false },
                ..BriefSubmissionView::default()
            },
            Vec::new(),
            false,
        );
        assert!(in_flight.locked && !in_flight.can_save_draft && !in_flight.can_save_and_start);

        let unreachable = BriefSubmissionView {
            status: BriefSubmitStatus::Unreachable {
                start: true,
                message: "timeout".into(),
            },
            ..BriefSubmissionView::default()
        };
        let lines = submission_lines(&unreachable);
        assert!(
            lines
                .iter()
                .any(|(_, t)| t.contains("may already have created a Backlog task"))
        );
        assert!(model(unreachable, Vec::new(), false).locked);

        let saved_draft = model(
            BriefSubmissionView {
                saved: Some(SavedBriefTask::of(&summary(false, true))),
                ..BriefSubmissionView::default()
            },
            Vec::new(),
            false,
        );
        assert!(saved_draft.locked && !saved_draft.can_save_draft);
        assert!(
            saved_draft.can_save_and_start,
            "a saved draft may still start"
        );

        let refused = model(
            BriefSubmissionView {
                status: BriefSubmitStatus::Refused(TaskSubmitError::Forbidden {
                    code: "node_access.required".into(),
                    message: "No access.".into(),
                }),
                ..BriefSubmissionView::default()
            },
            Vec::new(),
            false,
        );
        assert!(
            !refused.locked && refused.can_save_draft,
            "a refusal keeps the editor open"
        );
        assert!(
            refused
                .texts()
                .contains(&"No access. (node_access.required)".to_owned())
        );
    }

    #[test]
    fn brief_proposal_refusals_read_clearly() {
        let lines = |error: TaskSubmitError| -> Vec<String> {
            refusal_lines(&error).into_iter().map(|(_, t)| t).collect()
        };
        let conflict = lines(TaskSubmitError::SubmissionConflict {
            task_id: Some(77),
            message: "Already saved.".into(),
        });
        assert_eq!(conflict[0], "Already saved. Existing task #77.");
        let validation = lines(TaskSubmitError::Validation {
            fields: [("title".to_owned(), "is required".to_owned())].into(),
            message: "title: is required".into(),
        });
        assert_eq!(
            validation,
            ["Orbit refused the draft:", "title: is required"]
        );
        assert_eq!(
            lines(TaskSubmitError::RepositoryMismatch {
                message: "Not the Project's repository.".into()
            }),
            ["Not the Project's repository."]
        );
        assert_eq!(
            lines(TaskSubmitError::Rejected {
                status: 429,
                code: Some("rate_limited".into()),
                message: "Slow down.".into()
            }),
            ["Slow down. (429 rate_limited)"]
        );
    }
}
