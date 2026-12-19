import SwiftUI

/// Pull request reads and the review write over the environment's authenticated Station
/// connection (`ConnCore.pullRequest`), never Hub's unpinned write path.
@MainActor
struct StationPullRequest {
    let store: CoreStore
    let row: PullRequestRow

    /// Station names projects by its own ids, so the Hub row's project id is resolved to the
    /// Station project that lists this pull request.
    func reference() async throws -> [String: Any] {
        struct Entry: Decodable { let projectId, repository: String; let number: Int }
        struct Page: Decodable { let entries: [Entry] }
        let page = try await store.pullRequest(.list, input: [
            "state": "all", "host": row.host, "query": String(row.number), "limit": 50,
        ], as: Page.self)
        guard let entry = page.entries.first(where: {
            $0.number == row.number && $0.repository.caseInsensitiveCompare(row.repository) == .orderedSame
        }) else { throw PullRequestReviewError.stationProjectNotFound }
        return ["projectId": entry.projectId, "host": row.host, "repository": entry.repository, "number": row.number]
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

/// One changed file of a pull request, bound to the comparison its diff page showed.
struct ReviewFileView: View {
    let store: CoreStore
    let row: PullRequestRow
    let reference: [String: Any]
    let file: PullRequestRecord.FileChange
    let canComment: Bool
    @State private var line: FfiPatchLine?
    @State private var side: FfiReviewSide?
    @State private var draft = ""
    @State private var sending = false
    @State private var comments: [String: [String]] = [:]
    @State private var revision = 0
    @State private var error: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading) {
                if let error, line == nil { Text(error).foregroundStyle(.secondary) }
                PatchBody(patch: file.patch, comments: comments, comment: canComment && store.status == .connected ? { line = $0; side = nil } : nil)
            }
        }
        .task(id: revision) {
            do {
                let activity = try await store.hubShowPullRequestView(
                    project: row.projectSlug,
                    repository: row.repository,
                    host: row.host,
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
        }
        .safeAreaInset(edge: .bottom) {
            if store.showsOffline { OfflinePill(store: store).padding(.bottom, 8) }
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
                    if let error { Text(error).foregroundStyle(.red) }
                }
                .navigationTitle("Comment on line " + String(line?.number ?? 0))
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Cancel") { line = nil; draft = ""; error = nil }.disabled(sending)
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button("Submit") { Task { await submit() } }
                            .disabled(sending || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                      || (line?.marker == " " && side == nil))
                    }
                }
            }.interactiveDismissDisabled(!draft.isEmpty || sending)
        }
    }

    private func submit() async {
        guard !sending, let line else { return }
        sending = true
        defer { sending = false }
        do {
            let comment = try PullRequestReviewComment.draft(file: file, line: line, side: side, body: draft)
            try await StationPullRequest(store: store, row: row).submitReview(
                reference, revision: file.revision, verdict: "comment", body: "", comments: [comment]
            )
            revision += 1
            self.line = nil
            draft = ""
            error = nil
        } catch let refusal as FfiReviewCoordinateRefusal {
            self.error = refusal.refusalMessage
        } catch { self.error = error.localizedDescription }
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
