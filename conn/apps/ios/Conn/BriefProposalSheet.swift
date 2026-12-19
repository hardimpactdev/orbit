import SwiftUI

/// The preview of an accepted Orbit task brief proposal, editable only on the live open thread.
/// Edits are checked in Rust and live only here: Cancel, a swipe down or any thread, account,
/// connection or access change drops them. Save draft and Save and start send the accepted fields
/// to Hub through `CoreStore` (`BriefSubmission`), whose state outlives the sheet in memory. Nothing
/// runs a proposed command.
struct BriefProposalSheet: View {
    @Bindable var store: CoreStore
    let base: BriefProposalBaseCheck
    let onClose: () -> Void
    /// Opens the hosted Tasks panel; `nil` when no workspace navigation is attached.
    let onOpenTasks: (() -> Void)?
    /// Where this proposal's submission lives; `nil` before the environment is known (no submit).
    private let key: BriefSubmissionKey?
    /// The session and thread the sheet opened in, rechecked before any navigation.
    private let opened: BriefSourceContext
    @State private var editor: BriefProposalEditor
    @State private var confirmingDiscard = false
    @State private var navigationNotice: String?

    init(store: CoreStore, threadId: String, proposalId: String, proposal: FfiBriefProposal,
         base: BriefProposalBaseCheck, access: BriefProposalAccess,
         onClose: @escaping () -> Void, onOpenTasks: (() -> Void)? = nil) {
        self.store = store
        self.base = base
        self.onClose = onClose
        self.onOpenTasks = onOpenTasks
        self.key = store.briefSubmissionKey(threadId: threadId, proposalId: proposalId)
        self.opened = store.briefSourceContext(threadId: threadId)
        self._editor = State(initialValue: BriefProposalEditor(original: proposal, access: access))
    }

    private var submission: BriefSubmission { key.map(store.briefSubmission) ?? BriefSubmission() }
    /// Fields may be typed in: the thread allows it and no request, ambiguity or saved task locks them.
    private var fieldsEditable: Bool { editor.canEdit && !submission.locksEditing }
    /// The brief shown: the exact draft sent while it is locked, else the editor's preview.
    private var shownBrief: String {
        submission.locksEditing ? submission.snapshot?.brief ?? preview.briefMarkdown : preview.briefMarkdown
    }

    private var preview: FfiBriefProposal { editor.preview }
    private var original: FfiBriefProposal { editor.original }

    var body: some View {
        NavigationStack {
            Form {
                if let notice = editor.access.notice {
                    Section { Label(notice, systemImage: "lock").font(.footnote) }
                }
                submissionSection
                Section("Confirmed base") {
                    LabeledContent("Project", value: BriefProposalText.project(original))
                    LabeledContent("Repository", value: original.repo)
                    LabeledContent("Base ref", value: original.baseRef)
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Base commit").font(.footnote).foregroundStyle(.secondary)
                        Text(original.baseCommit).font(.footnote.monospaced()).textSelection(.enabled)
                            .accessibilityIdentifier("brief.baseCommit")
                        Label(base.label, systemImage: base.isChanged ? "exclamationmark.triangle"
                              : base == .matches ? "checkmark.circle" : "questionmark.circle")
                            .font(.footnote)
                            .foregroundStyle(base.isChanged ? Color.red : Color.secondary)
                            .accessibilityIdentifier("brief.baseCheck")
                    }
                }
                Section {
                    if preview.readiness.issues.isEmpty {
                        Label("Ready for todo", systemImage: "checkmark.circle")
                    }
                    ForEach(Array(preview.readiness.issues.enumerated()), id: \.offset) { _, issue in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(issue.message)
                            Text(issue.code).font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                    }
                } header: { Text("Readiness") } footer: {
                    Text("A valid proposal can still be incomplete; Hub keeps it out of todo until these are fixed.")
                }
                if !editor.otherErrors.isEmpty {
                    Section("Problems") { ForEach(editor.otherErrors, id: \.self) { Text($0).foregroundStyle(.red) } }
                }
                field("Title", "title", \.title, multiline: false)
                field("Problem", "problem", \.problem, hint: "One item per line.")
                field("Expected outcome", "expected_outcome", \.expectedOutcome, hint: "One item per line.")
                field("Guardrails", "guardrails", \.guardrails,
                      hint: "One per line: Decided, Must hold, Accepted limit or Out of scope, then a colon.")
                field("Proof", "proof", \.proof, hint: "Optional. Leave empty for no Proof section.")
                field("Excluded changes", "excluded_changes", \.excludedChanges, hint: "Optional. One item per line.")
                if original.subtasks.isEmpty {
                    Section("Deliverables") {
                        if original.deliverables.isEmpty { Text("None").foregroundStyle(.secondary) }
                        ForEach(Array(original.deliverables.enumerated()), id: \.offset) { _, d in deliverableRow(d) }
                    }
                } else {
                    ForEach(Array(original.subtasks.enumerated()), id: \.offset) { index, subtask in
                        Section("Subtask \(index + 1) of \(original.subtasks.count)") {
                            Text(subtask.title).font(.headline)
                            if !subtask.slice.isEmpty { LabeledContent("Slice", value: subtask.slice) }
                            ForEach(subtask.problem, id: \.self) { Text("Problem: \($0)") }
                            ForEach(subtask.expectedOutcome, id: \.self) { Text("Outcome: \($0)") }
                            ForEach(subtask.guardrails, id: \.self) { Text(BriefProposalText.guardrail($0)) }
                            if subtask.deliverables.isEmpty { Text("No deliverables").foregroundStyle(.secondary) }
                            ForEach(Array(subtask.deliverables.enumerated()), id: \.offset) { _, d in deliverableRow(d) }
                        }
                    }
                }
                Section("Brief preview") {
                    Text(shownBrief).font(.footnote.monospaced()).textSelection(.enabled)
                }
            }
            .confirmationDialog("Discard and start over?", isPresented: $confirmingDiscard, titleVisibility: .visible) {
                Button("Discard and start over", role: .destructive) {
                    if let key { store.discardBrief(key: key) }
                }
            } message: {
                Text("The earlier request may already have created a Backlog task in Hub. Starting over sends a new submission, which can save a second task.")
            }
            .navigationTitle("Task brief")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(editor.edited && !submission.locksEditing ? "Cancel" : "Close", action: onClose)
                        .accessibilityIdentifier("brief.cancel")
                }
            }
        }
    }

    private func binding(_ path: WritableKeyPath<FfiBriefProposalFields, String>) -> Binding<String> {
        Binding(get: { editor.fields[keyPath: path] }, set: { value in
            var next = editor.fields
            next[keyPath: path] = value
            editor.update(next)
        })
    }

    @ViewBuilder private func field(_ title: String, _ key: String, _ path: WritableKeyPath<FfiBriefProposalFields, String>,
                                    multiline: Bool = true, hint: String? = nil) -> some View {
        Section {
            if fieldsEditable {
                if multiline {
                    TextField(title, text: binding(path), axis: .vertical).lineLimit(2...12)
                } else {
                    TextField(title, text: binding(path))
                }
            } else {
                let text = key == "title" && submission.locksEditing ? submission.snapshot?.title ?? editor.fields[keyPath: path]
                    : editor.fields[keyPath: path]
                Text(text.isEmpty ? "None" : text).foregroundStyle(text.isEmpty ? .secondary : .primary)
                    .textSelection(.enabled)
            }
            ForEach(editor.errors(for: key), id: \.self) { Text($0).font(.footnote).foregroundStyle(.red) }
        } header: { Text(title) } footer: {
            if fieldsEditable, let hint { Text(hint) }
        }
    }

    private func deliverableRow(_ d: FfiBriefDeliverable) -> some View {
        let row = BriefProposalText.deliverable(d)
        return VStack(alignment: .leading, spacing: 2) {
            Text("\(row.kind) · \(row.id)").font(.caption).foregroundStyle(.secondary)
            Text(row.description)
            if !row.detail.isEmpty { Text(row.detail).font(.caption.monospaced()).foregroundStyle(.secondary) }
        }
    }

    // MARK: Save draft and Save and start

    @ViewBuilder private var submissionSection: some View {
        let s = submission
        let fields = editor.submissionFields
        if let task = s.task {
            Section {
                LabeledContent("Task", value: BriefSubmissionText.task(task.id))
                    .accessibilityIdentifier("brief.taskId")
                LabeledContent("Status", value: BriefSubmissionText.status(task))
                if task.startRequestedAt != nil {
                    Label("Start requested", systemImage: "play.circle").accessibilityIdentifier("brief.startRequested")
                }
                if let waiting = task.startWaiting {
                    Label(waiting.message, systemImage: "hourglass").font(.footnote)
                }
                Text(BriefSubmissionText.hubReadiness(task.todoReadiness)).font(.footnote)
                ForEach(Array((task.todoReadiness?.issues ?? []).enumerated()), id: \.offset) { _, issue in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(issue.message).font(.footnote)
                        Text(issue.code).font(.caption.monospaced()).foregroundStyle(.secondary)
                    }
                }
                openTasksButton
                if let failure = s.failure { Text(failure.summary).font(.footnote).foregroundStyle(.red) }
                if s.isAmbiguous {
                    Button("Retry") { if let key { store.retryBrief(key: key, editable: editor.canEdit) } }
                        .disabled(!s.canRetry(editable: editor.canEdit))
                } else if task.startRequestedAt == nil {
                    submitButton(.saveAndStart, s, fields)
                }
            } header: { Text("Saved in Hub") } footer: {
                Text("Saved tasks are edited in Tasks. Edits here no longer change the task.")
            }
        } else if case let .conflict(taskId, _)? = s.failure {
            Section("Already saved") {
                Label(s.failure?.summary ?? "", systemImage: "exclamationmark.triangle")
                if let taskId { LabeledContent("Task", value: BriefSubmissionText.task(taskId)) }
                openTasksButton
                Button("Discard and start over", role: .destructive) { confirmingDiscard = true }
                    .disabled(!s.canDiscard)
            }
        } else if s.isAmbiguous {
            Section("Not confirmed") {
                Label(s.failure?.summary ?? "", systemImage: "wifi.exclamationmark")
                Button("Retry") { if let key { store.retryBrief(key: key, editable: editor.canEdit) } }
                    .disabled(!s.canRetry(editable: editor.canEdit))
                    .accessibilityIdentifier("brief.retry")
                Button("Discard and start over", role: .destructive) { confirmingDiscard = true }
                    .disabled(!s.canDiscard)
            }
        } else if editor.canEdit, key != nil {
            Section {
                if let failure = s.failure {
                    Text(failure.summary).foregroundStyle(.red)
                    ForEach(failure.fieldErrors, id: \.field) { Text("\($0.field): \($0.message)").font(.footnote).foregroundStyle(.red) }
                }
                if s.isInFlight { ProgressView("Sending to Hub…") }
                submitButton(.saveDraft, s, fields)
                submitButton(.saveAndStart, s, fields)
            } header: { Text("Save to Hub") } footer: {
                Text(fields == nil ? "Fix the problems below to save." : "Saves a Backlog task. Save and start also asks Hub to start it.")
            }
        }
        if let navigationNotice {
            Section { Label(navigationNotice, systemImage: "lock").font(.footnote) }
        }
    }

    private func submitButton(_ action: BriefSubmitAction, _ s: BriefSubmission, _ fields: BriefSubmissionFields?) -> some View {
        Button(action.label) {
            if let key { store.submitBrief(action, key: key, fields: fields, editable: editor.canEdit) }
        }
        .disabled(!s.canSubmit(action, fields: fields, editable: editor.canEdit))
        .accessibilityIdentifier("brief.\(action.rawValue)")
    }

    @ViewBuilder private var openTasksButton: some View {
        if let onOpenTasks {
            Button("Open Tasks") {
                // Navigate only for the session and thread the sheet opened in.
                let check = BriefSourceCheck.recheck(opened: opened, current: store.briefSourceContext(threadId: opened.threadId))
                guard check == .allowed else { navigationNotice = check.notice; return }
                onClose()
                onOpenTasks()
            }
            .accessibilityIdentifier("brief.openTasks")
        }
    }
}
