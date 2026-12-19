import SwiftUI

extension PullRequestRow {
    /// The row a panel handoff names. Only the fields Station's reads take are known; the rest
    /// stay empty and are never shown.
    init(handoff: PullRequestCodeHandoff) {
        self.init(
            projectId: "", projectTitle: "", host: handoff.host ?? "", repository: handoff.repository,
            title: "", url: "", headBranch: "", baseBranch: "", projectSlug: nil, number: handoff.number,
            isDraft: false, additions: nil, deletions: nil, author: nil, labels: nil, checksState: nil,
            updatedAt: nil
        )
    }
}

extension CoreStore {
    /// The store already connected to `environmentId` (this one when `nil`), or `nil`. A panel
    /// handoff never connects, wakes or provisions an environment.
    func connectedStore(environmentId: String?) -> CoreStore? {
        guard let environmentId else { return self }
        if self.environmentId == environmentId || fleetID == environmentId { return self }
        return linked[environmentId]
            ?? linked.values.first { $0.environmentId == environmentId || $0.fleetID == environmentId }
    }
}

/// A pull request's code, opened natively from a hosted pull request panel. It shows exactly the
/// comparison the panel showed (`handoff.revision`), reads and writes only through Station, and
/// keeps comments as drafts until the reviewer submits the review. The calling panel stays
/// beneath it, so Back returns to the same page at the same position.
struct PullRequestCodeHandoffView: View {
    let store: CoreStore?
    let handoff: PullRequestCodeHandoff
    @Environment(\.connTheme) private var theme
    @State private var reference: [String: Any]?
    @State private var detail: PullRequestRecord.Detail?
    @State private var diff: PullRequestDiff?
    @State private var focused: PullRequestFileChange?
    @State private var failure: String?
    @State private var attempt = 0
    @State private var reviewing = false

    private var row: PullRequestRow { PullRequestRow(handoff: handoff) }
    /// Station reports another base or head than the panel showed: read-only, no new drafts.
    private var moved: Bool { detail.map { $0.revision != handoff.revision } ?? false }
    private var canComment: Bool { !moved && detail?.canCommentInline == true }
    private var verdicts: [String] { moved ? [] : detail?.allowedVerdicts ?? [] }

    var body: some View {
        Group {
            if let failure {
                VStack(spacing: 12) {
                    Text(failure).multilineTextAlignment(.center).foregroundStyle(theme.mutedForeground)
                        .accessibilityIdentifier("pr.handoff.error")
                    Button("Try again") { attempt += 1 }
                }
                .padding(32)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let store, let reference, let diff {
                if let focused {
                    ReviewFileView(store: store, row: row, reference: reference, file: focused,
                                   canComment: canComment, verdicts: verdicts) { attempt += 1 }
                } else {
                    fileList(store: store, reference: reference, diff: diff)
                }
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .safeAreaInset(edge: .top) {
            if moved {
                Text("This pull request changed since the panel showed it. These are the changes the panel showed; refresh the panel to review the new ones.")
                    .font(.system(size: 13)).foregroundStyle(theme.mutedForeground)
                    .padding(.horizontal, 20).padding(.vertical, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(theme.background)
                    .accessibilityIdentifier("pr.handoff.moved")
            }
        }
        .background(theme.background.ignoresSafeArea())
        .navigationTitle("#\(handoff.number)")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(.hidden, for: .bottomBar)
        .task(id: attempt) { await load() }
    }

    private func fileList(store: CoreStore, reference: [String: Any], diff: PullRequestDiff) -> some View {
        List {
            if !verdicts.isEmpty {
                PendingReviewNotice(key: store.reviewKey(row, revision: handoff.revision), canReview: true) { reviewing = true }
            }
            ForEach(diff.files) { file in
                NavigationLink {
                    ReviewFileView(store: store, row: row, reference: reference, file: file,
                                   canComment: canComment, verdicts: verdicts) { attempt += 1 }
                } label: {
                    HStack {
                        Text(file.patch.path).lineLimit(1).truncationMode(.head)
                        Spacer(minLength: 8)
                        FileLineStats(additions: file.additions, deletions: file.deletions)
                    }
                }
                .accessibilityIdentifier("pr.handoff.file.\(file.patch.path)")
            }
            ForEach(diff.omitted, id: \.self) { path in
                LabeledContent(path, value: diff.canReadOmitted ? "Not loaded" : "Diff unavailable")
            }
            if diff.files.isEmpty && diff.omitted.isEmpty { Text("No changed files").foregroundStyle(theme.mutedForeground) }
        }
        .listStyle(.plain)
        .sheet(isPresented: $reviewing) {
            PullRequestReviewSheet(store: store, row: row, reference: reference,
                                   key: store.reviewKey(row, revision: handoff.revision), verdicts: verdicts) { attempt += 1 }
        }
    }

    private func load() async {
        failure = nil
        guard let store else { failure = PullRequestReviewError.environmentUnavailable.errorDescription; return }
        // The panel showed the pull request to one account; another account's review never opens.
        if let expected = handoff.expectedAccountId, store.reviewAccount != expected {
            failure = PullRequestReviewError.otherAccount.errorDescription
            return
        }
        do {
            let station = StationPullRequest(store: store, row: row)
            let reference: [String: Any]
            if let known = self.reference { reference = known } else {
                reference = try await station.reference()
                self.reference = reference
            }
            detail = try await station.detail(reference)
            // Pinned to the panel's comparison, never Station's newest one.
            let diff = try await station.diff(reference, revision: handoff.revision)
            var focused: PullRequestFileChange?
            if let path = handoff.path {
                focused = diff.files.first { $0.patch.newPath == path || $0.patch.path == path }
                    ?? handoff.oldPath.flatMap { old in diff.files.first { $0.patch.oldPath == old } }
                if focused == nil, diff.canReadOmitted, diff.omitted.contains(path) {
                    focused = try await station.file(reference, path: path, revision: handoff.revision)
                }
            }
            self.focused = focused
            self.diff = diff
        } catch {
            if !Task.isCancelled { failure = error.localizedDescription }
        }
    }
}
