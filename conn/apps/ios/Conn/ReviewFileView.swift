import SwiftUI

/// Pull request reads and the review write over the environment's authenticated Station
/// connection (`ConnCore.pullRequest`), never Hub's unpinned write path.
@MainActor
struct StationPullRequest {
    let store: CoreStore
    let row: PullRequestRow
    /// The source-control account (`PullRequestRef.expectedAccountId`, e.g. the GitHub user id)
    /// the caller saw this pull request as. Station refuses detail, diff and review writes when
    /// the signed-in account on `host` is another one.
    var expectedAccountId: String? = nil

    /// Station names projects by its own ids, so the Hub row's project id is resolved to the
    /// Station project that lists this pull request.
    func reference() async throws -> [String: Any] {
        struct Entry: Decodable { let projectId, repository: String; let number: Int; let host: String? }
        struct Page: Decodable { let entries: [Entry] }
        var input: [String: Any] = ["state": "all", "query": String(row.number), "limit": 50]
        if !row.host.isEmpty { input["host"] = row.host }
        let page = try await store.pullRequest(.list, input: input, as: Page.self)
        let matches = page.entries.filter {
            $0.number == row.number && $0.repository.caseInsensitiveCompare(row.repository) == .orderedSame
                && (row.host.isEmpty || ($0.host ?? row.host).caseInsensitiveCompare(row.host) == .orderedSame)
        }
        // Without a host, two hosts holding the same repository name would be a guess.
        guard let entry = matches.first, matches.count == 1 || !row.host.isEmpty else {
            throw PullRequestReviewError.stationProjectNotFound
        }
        let host = row.host.isEmpty ? entry.host ?? "" : row.host
        guard !host.isEmpty else { throw PullRequestReviewError.stationProjectNotFound }
        return Self.reference(projectId: entry.projectId, host: host, repository: entry.repository,
                              number: row.number, expectedAccountId: expectedAccountId)
    }

    /// Station's `PullRequestRef`. `expectedAccountId` rides along unchanged for Station's own
    /// routed-identity check; nothing compares it here.
    nonisolated static func reference(projectId: String, host: String, repository: String, number: Int,
                                      expectedAccountId: String?) -> [String: Any] {
        var reference: [String: Any] = ["projectId": projectId, "host": host, "repository": repository, "number": number]
        if let expectedAccountId { reference["expectedAccountId"] = expectedAccountId }
        return reference
    }

    func detail(_ reference: [String: Any]) async throws -> PullRequestRecord.Detail {
        try await store.pullRequest(.detail, input: reference, as: PullRequestRecord.Detail.self)
    }

    /// Every diff page on `revision`.
    func diff(_ reference: [String: Any], revision: PullRequestRevision) async throws -> PullRequestDiff {
        var pages: [PullRequestDiffPage] = []
        var cursor: String?
        var cursors = Set<String>()
        repeat {
            var input = reference.merging(revision.payload) { _, pinned in pinned }
            if let cursor { input["cursor"] = cursor }
            let page = try await store.pullRequest(.diff, input: input, as: PullRequestDiffPage.self)
            try Task.checkCancellation()
            guard page.revision == revision else { throw PullRequestReviewError.mixedRevisions }
            pages.append(page)
            guard let next = page.nextCursor, cursors.insert(next).inserted else { break }
            cursor = next
        } while true
        let assembled = pages
        return try await Task.detached { try PullRequestDiff.assemble(assembled, revision: revision) }.value
    }

    /// One file the paged diff left out, on `revision`.
    func file(_ reference: [String: Any], path: String, revision: PullRequestRevision) async throws -> PullRequestRecord.FileChange? {
        var input = reference.merging(revision.payload) { _, pinned in pinned }
        input["path"] = path
        let page = try await store.pullRequest(.diff, input: input, as: PullRequestDiffPage.self)
        let diff = try await Task.detached { try PullRequestDiff.assemble([page], revision: revision) }.value
        return diff.files.first { $0.patch.path == path || $0.patch.newPath == path || $0.patch.oldPath == path }
    }

    /// Submits a review pinned to `revision`; Station refuses it when the base or head moved.
    func submitReview(_ reference: [String: Any], revision: PullRequestRevision, verdict: String,
                      body: String, comments: [[String: Any]]) async throws {
        struct Ignored: Decodable {}
        var input = reference.merging(revision.payload) { _, pinned in pinned }
        input["verdict"] = verdict
        input["body"] = body
        input["comments"] = comments
        _ = try await store.pullRequest(.submitReview, input: input, as: Ignored.self)
    }
}

extension CoreStore {
    /// The draft key for `row` on `revision`, for this store's account and environment.
    func reviewKey(_ row: PullRequestRow, revision: PullRequestRevision) -> PullRequestReviewKey {
        PullRequestReviewKey(account: reviewAccount, environment: attachmentEnvironment, host: row.host,
                             repository: row.repository, number: row.number, revision: revision)
    }
}

extension PullRequestRecord.Detail {
    /// Verdicts this viewer may give that the host also supports.
    var allowedVerdicts: [String] { viewerPermissions.verdicts.filter { capabilities.review.verdicts.contains($0) } }

    /// Whether this viewer may leave line comments, on a host that takes them.
    var canCommentInline: Bool {
        capabilities.review.inlineComment == true && viewerPermissions.comment == true
            && capabilities.review.verdicts.contains("comment") && viewerPermissions.verdicts.contains("comment")
    }
}

/// One changed file of a pull request, bound to the comparison its diff page showed. A tapped
/// line becomes a draft comment for the review on that comparison; nothing is sent until the
/// reviewer submits the review (`PullRequestReviewSheet`).
struct ReviewFileView: View {
    let store: CoreStore
    let row: PullRequestRow
    let reference: [String: Any]
    let file: PullRequestRecord.FileChange
    let canComment: Bool
    /// Verdicts the viewer may give and the host supports; empty hides the review button.
    var verdicts: [String] = []
    var onSubmitted: () -> Void = {}
    @State private var line: FfiPatchLine?
    @State private var side: FfiReviewSide?
    @State private var draft = ""
    @State private var comments: [String: [String]] = [:]
    @State private var error: String?
    @State private var draftError: String?
    @State private var reviewing = false
    private var drafts: PullRequestReviewDrafts { .shared }
    private var key: PullRequestReviewKey { store.reviewKey(row, revision: file.revision) }

    var body: some View {
        let path = file.patch.newPath.flatMap { $0 == "/dev/null" ? nil : $0 } ?? file.patch.path
        let notes = comments.merging(drafts.notes(for: key, path: path)) { $0 + $1 }
        ScrollView {
            VStack(alignment: .leading) {
                if let error { Text(error).foregroundStyle(.secondary) }
                PatchBody(patch: file.patch, comments: notes, comment: canComment ? { line = $0; side = nil; draftError = nil } : nil)
            }
        }
        .task {
            do {
                let activity = try await store.hubShowPullRequestView(
                    project: row.projectSlug,
                    repository: row.repository,
                    host: row.host.isEmpty ? nil : row.host,
                    number: row.number,
                    view: "activity",
                    as: PullRequestRecord.Activity.self
                )
                var anchored: [String: [String]] = [:]
                for thread in activity.reviewThreads where !thread.isOutdated {
                    guard let line = thread.line, let side = thread.side,
                          thread.path == (file.patch.newPath ?? file.patch.oldPath) || (side == "left" && thread.path == file.patch.oldPath) else { continue }
                    anchored[side + String(line), default: []] += thread.comments.map(\.body)
                }
                comments = anchored
            } catch { if !Task.isCancelled { self.error = error.localizedDescription } }
        }
        .navigationTitle((file.patch.path as NSString).lastPathComponent)
        .toolbar(.hidden, for: .bottomBar)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 0) {
                    Text((file.patch.path as NSString).lastPathComponent).font(.system(size: 17, weight: .semibold)).lineLimit(1)
                    FileLineStats(additions: file.additions, deletions: file.deletions).font(.system(size: 12))
                }
            }
            if !verdicts.isEmpty {
                ToolbarItem(placement: .topBarTrailing) {
                    let count = drafts.comments(for: key).count
                    Button(count == 0 ? "Review" : "Review (\(count))") { reviewing = true }
                        .accessibilityIdentifier("pr.review.open")
                }
            }
        }
        .safeAreaInset(edge: .bottom) {
            if store.showsOffline { OfflinePill(store: store).padding(.bottom, 8) }
        }
        .sheet(isPresented: $reviewing) {
            PullRequestReviewSheet(store: store, row: row, reference: reference, key: key,
                                   verdicts: verdicts, onSubmitted: onSubmitted)
        }
        .sheet(isPresented: Binding(get: { line != nil }, set: { if !$0 { line = nil } })) {
            NavigationStack {
                Form {
                    if line?.marker == " " {
                        // A context line sits on both sides; GitHub needs the one the reviewer means.
                        Picker("Side", selection: $side) {
                            Text("Base").tag(FfiReviewSide?.some(.left))
                            Text("Head").tag(FfiReviewSide?.some(.right))
                        }.pickerStyle(.segmented)
                    }
                    TextField("Comment", text: $draft, axis: .vertical)
                        .accessibilityIdentifier("pr.draft.body")
                    Text("Added to your pending review. Nothing is posted until you submit the review.")
                        .font(.footnote).foregroundStyle(.secondary)
                    if let draftError { Text(draftError).foregroundStyle(.red) }
                }
                .navigationTitle("Comment on line " + String(line?.number ?? 0))
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Cancel") { line = nil; draft = ""; draftError = nil }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Add") { addDraft() }
                            .accessibilityIdentifier("pr.draft.add")
                            .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                      || (line?.marker == " " && side == nil))
                    }
                }
            }.interactiveDismissDisabled(!draft.isEmpty)
        }
    }

    /// Places the comment through the shared Rust coordinates and keeps it as a draft. A refused
    /// coordinate keeps the sheet open with the mapper's reason; nothing is approximated.
    private func addDraft() {
        guard let line else { return }
        do {
            let comment = try PullRequestReviewComment.comment(
                file: file, line: line, side: side,
                body: draft.trimmingCharacters(in: .whitespacesAndNewlines)
            )
            drafts.add(comment, to: key)
            self.line = nil
            draft = ""
            draftError = nil
        } catch let refusal as FfiReviewCoordinateRefusal {
            draftError = refusal.refusalMessage
        } catch { draftError = error.localizedDescription }
    }
}

/// `FileStats`: +additions and −deletions 5pt apart, each hidden at zero; 14pt unless set.
struct FileLineStats: View {
    let additions: Int
    let deletions: Int
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        HStack(spacing: 5) {
            if additions > 0 { Text("+\(additions)").foregroundStyle(AdaptiveColor.emerald700300.color(colorScheme)) }
            if deletions > 0 { Text("−\(deletions)").foregroundStyle(theme.destructive) }
        }
        .font(.system(size: 14))
        .monospacedDigit()
        .fixedSize()
    }
}
