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

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};

use conn_contract::brief_proposal::{
    Deliverable, FieldError, FileChange, Guardrail, GuardrailKind, OrbitTaskBriefProposal,
    Readiness,
};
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
use super::{ChatView, icons, markdown};
use crate::a11y::ConnA11yExt as _;
use crate::theme::MONO_FONT;

/// An edit's key: the thread, then the proposal's tool item.
pub(super) type BriefKey = (String, String);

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

/// The work the proposal splits into: the task's own deliverables, or ordered subtasks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProposedWork {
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
}

impl BriefCardModel {
    fn new(shown: &OrbitTaskBriefProposal) -> Self {
        let project = match &shown.project.name {
            Some(name) if !name.trim().is_empty() => {
                format!("{name} ({}, #{})", shown.project.slug, shown.project.id)
            }
            _ => format!("{} (#{})", shown.project.slug, shown.project.id),
        };
        let work = if shown.subtasks.is_empty() {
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
        }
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
            ProposedWork::Deliverables(lines) => out.extend(lines.iter().cloned()),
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
        let mut model = BriefCardModel::new(edit.map_or(proposal, |e| &e.last_valid));
        model.read_only = self.read_only;
        if let Some(edit) = edit {
            model.edited = edit.last_valid != *proposal || !edit.errors.is_empty();
            model.editing = edit.open && !self.read_only;
            model.errors = edit.errors.iter().map(field_error_text).collect();
        }
        Some(model)
    }

    /// Opens the editor on `item`, keeping a previous edit's text.
    pub(super) fn start_brief_edit(
        &mut self,
        item: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.read_only {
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
    pub(super) fn cancel_brief_edit(&mut self, item: &str, cx: &mut Context<'_, Self>) {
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
        if !model.read_only {
            header = header.child(self.render_brief_actions(item, &model, cx));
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
}
