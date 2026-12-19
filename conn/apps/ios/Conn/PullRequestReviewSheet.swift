import SwiftUI

/// Submits one review: a verdict, a summary and every pending draft comment, with both full
/// commits, in one authorized Station call (`ConnCore.pullRequest` `SubmitReview`).
///
/// The sheet reads the pull request again on open and again before sending. When the base or
/// head moved since the comments were placed, submission is blocked and the drafts stay as they
/// are; they are never moved to the new diff. A failed submission keeps everything. Drafts go
/// only on a confirmed submission or when the reviewer discards them.
struct PullRequestReviewSheet: View {
    let store: CoreStore
    let row: PullRequestRow
    let reference: [String: Any]
    /// The review the drafts belong to, on the comparison the reviewer saw.
    let key: PullRequestReviewKey
    /// Verdicts the viewer may give and the host supports.
    let verdicts: [String]
    var onSubmitted: () -> Void = {}

    @Environment(\.dismiss) private var dismiss
    @State private var verdict: String
    @State private var summary = ""
    @State private var submitting = false
    @State private var error: String?
    /// The pull request's base and head as Station last reported them.
    @State private var current: PullRequestRevision?
    @State private var checked = false
    @State private var confirmDiscard = false
    private var drafts: PullRequestReviewDrafts { .shared }

    init(store: CoreStore, row: PullRequestRow, reference: [String: Any], key: PullRequestReviewKey,
         verdicts: [String], onSubmitted: @escaping () -> Void = {}) {
        self.store = store
        self.row = row
        self.reference = reference
        self.key = key
        self.verdicts = verdicts
        self.onSubmitted = onSubmitted
        _verdict = State(initialValue: verdicts.contains("comment") ? "comment" : verdicts.first ?? "")
    }

    private var moved: Bool { checked && current != key.revision }

    var body: some View {
        let comments = drafts.comments(for: key)
        NavigationStack {
            Form {
                if moved {
                    Section {
                        Text(PullRequestReviewError.moved.errorDescription ?? "")
                            .foregroundStyle(.red)
                            .accessibilityIdentifier("pr.review.moved")
                    }
                }
                Section("Verdict") {
                    Picker("Verdict", selection: $verdict) {
                        ForEach(verdicts, id: \.self) { verdict in
                            Text(Self.label(verdict)).tag(verdict)
                        }
                    }
                    .pickerStyle(.inline)
                    .labelsHidden()
                    .accessibilityIdentifier("pr.review.verdict")
                }
                Section("Summary") {
                    TextField("Leave a comment", text: $summary, axis: .vertical)
                        .lineLimit(3...8)
                        .accessibilityIdentifier("pr.review.body")
                }
                Section(comments.isEmpty ? "No line comments" : "\(comments.count) line \(comments.count == 1 ? "comment" : "comments")") {
                    ForEach(comments) { comment in
                        VStack(alignment: .leading, spacing: 2) {
                            Text("\((comment.path as NSString).lastPathComponent) · \(comment.position.lineLabel)")
                                .font(.footnote).foregroundStyle(.secondary)
                            Text(comment.body).lineLimit(4)
                        }
                        .accessibilityElement(children: .combine)
                    }
                    .onDelete { offsets in
                        for index in offsets { drafts.remove(comments[index].id, from: key) }
                    }
                    .deleteDisabled(submitting)
                }
                if let error {
                    Section { Text(error).foregroundStyle(.red).accessibilityIdentifier("pr.review.error") }
                }
                if !comments.isEmpty {
                    Section {
                        Button("Discard pending review", role: .destructive) { confirmDiscard = true }
                            .disabled(submitting)
                            .accessibilityIdentifier("pr.review.discard")
                    }
                }
            }
            .navigationTitle("Submit review")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") { dismiss() }.disabled(submitting)
                }
                ToolbarItem(placement: .confirmationAction) {
                    if submitting {
                        ProgressView()
                    } else {
                        Button("Submit") { Task { await submit() } }
                            .disabled(moved || verdict.isEmpty)
                            .accessibilityIdentifier("pr.review.submit")
                    }
                }
            }
            .confirmationDialog("Discard \(comments.count) pending \(comments.count == 1 ? "comment" : "comments")?",
                                isPresented: $confirmDiscard, titleVisibility: .visible) {
                Button("Discard", role: .destructive) { drafts.discard(key) }
            }
        }
        .interactiveDismissDisabled(submitting)
        .task { await check() }
    }

    static func label(_ verdict: String) -> String {
        switch verdict {
        case "approve": "Approve"
        case "request-changes", "request_changes": "Request changes"
        case "comment": "Comment"
        default: verdict.replacingOccurrences(of: "-", with: " ").replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    /// Reads the pull request's base and head now.
    @discardableResult
    private func check() async -> PullRequestRevision? {
        do {
            let detail = try await StationPullRequest(store: store, row: row).detail(reference)
            current = detail.revision
            checked = true
            if current == nil { error = PullRequestReviewError.unpinned.errorDescription }
            return current
        } catch {
            if !Task.isCancelled { self.error = error.localizedDescription }
            return nil
        }
    }

    private func submit() async {
        guard !submitting else { return }
        submitting = true
        defer { submitting = false }
        error = nil
        // The base or head may have moved while the sheet was open: read them again first.
        guard let now = await check() else { return }
        let station = StationPullRequest(store: store, row: row)
        let key = key
        let verdict = verdict
        let summary = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        do {
            try await drafts.submit(key, current: now, verdict: verdict, body: summary) { comments in
                try await station.submitReview(reference, revision: key.revision, verdict: verdict,
                                               body: summary, comments: comments)
            }
            onSubmitted()
            dismiss()
        } catch {
            self.error = error.localizedDescription
        }
    }
}
