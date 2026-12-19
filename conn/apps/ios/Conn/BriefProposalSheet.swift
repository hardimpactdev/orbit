import SwiftUI

/// The preview of an accepted Orbit task brief proposal, editable only on the live open thread.
/// Edits are checked in Rust and live only here: Cancel, a swipe down or any thread, account,
/// connection or access change drops them. Nothing saves a draft, writes to Hub, starts a task
/// or runs a proposed command.
struct BriefProposalSheet: View {
    let base: BriefProposalBaseCheck
    let onClose: () -> Void
    @State private var editor: BriefProposalEditor

    init(proposal: FfiBriefProposal, base: BriefProposalBaseCheck, access: BriefProposalAccess, onClose: @escaping () -> Void) {
        self.base = base
        self.onClose = onClose
        self._editor = State(initialValue: BriefProposalEditor(original: proposal, access: access))
    }

    private var preview: FfiBriefProposal { editor.preview }
    private var original: FfiBriefProposal { editor.original }

    var body: some View {
        NavigationStack {
            Form {
                if let notice = editor.access.notice {
                    Section { Label(notice, systemImage: "lock").font(.footnote) }
                }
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
                    Text(preview.briefMarkdown).font(.footnote.monospaced()).textSelection(.enabled)
                }
            }
            .navigationTitle("Task brief")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(editor.edited ? "Cancel" : "Close", action: onClose)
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
            if editor.canEdit {
                if multiline {
                    TextField(title, text: binding(path), axis: .vertical).lineLimit(2...12)
                } else {
                    TextField(title, text: binding(path))
                }
            } else {
                let text = editor.fields[keyPath: path]
                Text(text.isEmpty ? "None" : text).foregroundStyle(text.isEmpty ? .secondary : .primary)
                    .textSelection(.enabled)
            }
            ForEach(editor.errors(for: key), id: \.self) { Text($0).font(.footnote).foregroundStyle(.red) }
        } header: { Text(title) } footer: {
            if editor.canEdit, let hint { Text(hint) }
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
}
