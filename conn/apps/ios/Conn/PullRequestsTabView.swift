import Observation
import SwiftUI

/// One open pull request as Hub lists it (`HubPullRequestEntry`).
struct PullRequestRow: Codable, Identifiable, Hashable {
    let projectId, projectTitle, host, repository, title, url, headBranch, baseBranch: String
    /// Hub's project for the pull request. `nil` for a thread's linked pull request, whose project
    /// is looked up in Hub when it opens.
    let projectSlug: String?
    let number: Int
    let isDraft: Bool
    let additions: Int?
    let deletions: Int?
    struct Actor: Codable, Hashable { let login: String }
    struct LabelValue: Codable, Hashable { let name: String }
    let author: Actor?
    let labels: [LabelValue]?
    let checksState: String?
    let updatedAt: String?
    var id: String { url }
    var status: String {
        if isDraft { return "Draft" }
        switch checksState {
        case "pending": return "Checks running"
        case "passing": return "Checks passed"
        case "failing": return "Checks failed"
        default: return "Open"
        }
    }
}

/// One page of Hub's pull request list (`HubPullRequestListResponse`).
struct HubPullRequestPage: Decodable {
    struct Sync: Decodable { let notice: String? }
    let entries: [PullRequestRow]
    let nextCursor: String?
    let truncated: Bool
    let sync: Sync?

    static func decode(_ raw: String) throws -> HubPullRequestPage {
        try JSONDecoder().decode(HubPullRequestPage.self, from: Data(raw.utf8))
    }
}

/// One pull request view from Hub (`HubPullRequestViewResponse`): the payload is under `data`.
/// File level because Swift does not allow a type nested in a generic function.
struct HubPullRequestView<Payload: Decodable>: Decodable {
    let data: Payload

    static func decode(_ raw: String) throws -> Payload {
        try JSONDecoder().decode(HubPullRequestView<Payload>.self, from: Data(raw.utf8)).data
    }
}

/// Which Hub project a pull request belongs to.
enum HubPullRequestProject {
    private struct Lookup: Decodable {
        struct Entry: Decodable { let projectSlug: String }
        let entry: Entry
    }

    /// The row's own project, else one already looked up, else Hub's lookup by repository and number.
    @MainActor
    static func resolve(_ row: PullRequestRow, known: String?,
                        lookup: () async throws -> String) async throws -> String {
        if let slug = row.projectSlug, !slug.isEmpty { return slug }
        if let known, !known.isEmpty { return known }
        return try await lookup()
    }

    /// The project slug in Hub's lookup reply (`HubPullRequestLookupResponse`).
    static func decodeLookup(_ raw: String) throws -> String {
        let slug = try JSONDecoder().decode(Lookup.self, from: Data(raw.utf8)).entry.projectSlug
        guard !slug.isEmpty else {
            throw DecodingError.dataCorrupted(.init(codingPath: [], debugDescription: "Hub named no project for the pull request."))
        }
        return slug
    }
}

/// The body of Hub's `review` write (`ReviewBody`). `commitId` pins the review, and every line
/// comment in it, to the head commit whose diff was read.
struct HubReviewBody: Encodable, Equatable {
    struct Comment: Encodable, Equatable {
        let path, body: String
        let line: Int
        let side: String
    }
    let verdict: String
    let body: String
    let commitId: String?
    let comments: [Comment]

    /// A verdict on the pull request as a whole.
    static func verdict(_ verdict: String, body: String, head: String?) -> HubReviewBody {
        HubReviewBody(verdict: verdict, body: body, commitId: head, comments: [])
    }

    /// One comment on a diff line, sent as a `comment` review for `head`. Added and context lines
    /// sit on the new side, deleted lines on the old; a hunk header carries no line and sends nothing.
    static func lineComment(_ text: String, on line: FfiPatchLine, in file: FfiFilePatch, head: String) -> HubReviewBody? {
        guard !head.isEmpty else { return nil }
        let number: UInt32
        let side: String
        switch (line.oldLine, line.newLine) {
        case let (_, new?): (number, side) = (new, "RIGHT")
        case let (old?, nil): (number, side) = (old, "LEFT")
        case (nil, nil): return nil
        }
        let comment = Comment(path: reviewPath(file), body: text, line: Int(number), side: side)
        return HubReviewBody(verdict: "comment", body: "", commitId: head, comments: [comment])
    }

    /// The path GitHub anchors review comments to: the new path, or the old one for a deleted file.
    static func reviewPath(_ file: FfiFilePatch) -> String {
        [file.newPath, file.oldPath].compactMap { $0 }.first { !$0.isEmpty && $0 != "/dev/null" } ?? file.path
    }

    func json() throws -> String {
        String(decoding: try JSONEncoder().encode(self), as: UTF8.self)
    }
}

/// Which head commit a pull request's reviews are sent for.
struct PullRequestReviewRevision: Equatable {
    /// The head of the detail last read.
    private(set) var detailHead: String?
    /// The head of the diff on screen; `nil` once newer commits make it stale.
    private(set) var diffHead: String?
    /// The head of the last diff read, kept after it goes stale.
    private(set) var reviewedHead: String?

    /// Line comments go only to the head of the diff on screen.
    var commentHead: String? { diffHead }
    /// A verdict is for the code that was read; before any diff, for the detail on screen.
    var verdictHead: String? { reviewedHead ?? detailHead }

    /// Records a detail read. Returns `true` when it names a head other than the diff on screen,
    /// which is then stale.
    mutating func detailLoaded(head: String?) -> Bool {
        detailHead = head
        guard let diffHead, head != diffHead else { return false }
        self.diffHead = nil
        return true
    }

    mutating func diffLoaded(head: String) {
        diffHead = head
        reviewedHead = head
        detailHead = head
    }
}

/// A pull request's whole diff, read for one head commit.
struct PullRequestDiffLoad: Sendable {
    let head: String
    let patches: [String]
    let omitted: Set<String>
    let truncated: Bool

    enum Failure: LocalizedError {
        case noHead
        case headMoved

        var errorDescription: String? {
            switch self {
            case .noHead: "Hub did not say which commit the pull request is at."
            case .headMoved: "The pull request kept changing while its code loaded. Try again."
            }
        }
    }

    /// Hub caches detail and diff separately, and Hub's diff names no commit. So the head is read
    /// fresh before and after every diff page (`evict` drops Hub's cached views): the diff is kept
    /// only when both reads agree, and read once more when a push landed in between.
    @MainActor
    static func load(evict: () async throws -> Void, head: () async throws -> String?,
                     page: (_ cursor: String?) async throws -> PullRequestRecord.DiffPage,
                     attempts: Int = 2) async throws -> PullRequestDiffLoad {
        for _ in 0..<attempts {
            try await evict()
            guard let before = try await head(), !before.isEmpty else { throw Failure.noHead }
            var cursor: String? = nil
            var cursors = Set<String>()
            var patches: [String] = []
            var omitted = Set<String>()
            var truncated = false
            while true {
                let next = try await page(cursor)
                try Task.checkCancellation()
                patches.append(next.patch)
                omitted.formUnion(next.omittedFileStats?.map(\.path) ?? [])
                truncated = truncated || next.truncated
                guard let more = next.nextCursor, cursors.insert(more).inserted else { break }
                cursor = more
            }
            try await evict()
            if try await head() == before {
                return PullRequestDiffLoad(head: before, patches: patches, omitted: omitted, truncated: truncated)
            }
        }
        throw Failure.headMoved
    }
}

struct PullRequestsTabView: View {
    let store: CoreStore
    let searchQuery: String
    @Bindable var model: WorkspacePullRequests
    @Environment(\.connTheme) private var theme
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        let candidates = model.candidates(query: searchQuery)
        let selected = model.selected(query: searchQuery)
        // The title, counts and status filter live in the navigation bar (`WorkspaceRootView`).
        ScrollView {
            LazyVStack(spacing: 0) {
                if model.loading { ProgressView() }
                if let failure = model.failure {
                    Text(failure).foregroundStyle(theme.mutedForeground).padding()
                        .accessibilityIdentifier("pr.failure")
                }
                if let notice = model.notice { Text(notice).foregroundStyle(theme.mutedForeground).padding() }
                if model.showsEmptyState(query: searchQuery) {
                    let empty = candidates.isEmpty && searchQuery.isEmpty
                    VStack(spacing: 4) {
                        Text(empty ? "No pull requests" : "No matching pull requests")
                            .font(.system(size: 16, weight: .medium))
                            .foregroundStyle(theme.foreground)
                        if empty {
                            Text("Pull requests from connected environments will appear here.")
                                .font(.system(size: 15)).foregroundStyle(theme.mutedForeground)
                        }
                    }.multilineTextAlignment(.center).padding(.horizontal, 32).padding(.vertical, 40)
                }
                ForEach(selected) { row in
                    NavigationLink(value: WorkspaceRoute.pullRequest(row)) {
                        ProjectListRow(project: row.projectTitle, status: .dot(statusDot(row)), title: row.title) {
                            if let additions = row.additions, let deletions = row.deletions, additions > 0 || deletions > 0 {
                                HStack(spacing: 4) {
                                    Text("+\(additions)").foregroundStyle(AdaptiveColor.emerald700300.color(colorScheme))
                                    Text("−\(deletions)").foregroundStyle(theme.destructive)
                                }.font(.system(size: 14).monospacedDigit()).fixedSize()
                            }
                        } meta: {
                            HStack(spacing: 4) {
                                ForEach(Array(["#" + String(row.number), row.author?.login, row.status].compactMap { $0 }.enumerated()), id: \.offset) { index, part in
                                    if index > 0 { Text("·") }
                                    Text(part).monospacedDigit().lineLimit(1)
                                }
                            }
                            Spacer(minLength: 4)
                            if let age = shortAge(row.updatedAt) { Text(age + " ago").monospacedDigit().fixedSize() }
                        }
                    }.buttonStyle(.plain).accessibilityIdentifier("pr.row.\(row.repository).\(row.number)")
                    .padding(.top, row.id == selected.first?.id ? 4 : 0)
                }
            }
        }
        .background(theme.background)
        .refreshable { await model.refresh(store: store) }
    }

    /// The lab's `dotStates`: draft and plain open grey, running blue, passed green, failed amber.
    private func statusDot(_ row: PullRequestRow) -> StatusDotState {
        if row.isDraft { return .waiting }
        switch row.checksState {
        case "pending": return .working
        case "failing": return .limited
        case "passing": return .done
        default: return .waiting
        }
    }
}

@MainActor
@Observable
final class WorkspacePullRequests {
    var rows: [PullRequestRow] = []
    private var request = UUID()
    /// The notice waiting to be read, and the read the last one led to, with the visit they came in.
    @ObservationIgnored private var pendingRead: (visit: UUID, task: Task<Void, Never>)?
    @ObservationIgnored private var noticeRead: (visit: UUID, task: Task<Void, Never>)?
    @ObservationIgnored private let debounce: Duration
    /// Why the last read failed. The rows from the read before stay on screen.
    private(set) var failure: String?
    /// Hub's note about its sync (`sync.notice`).
    private(set) var notice: String?
    var loading = true
    var filter = "All"

    /// - Parameter debounce: how long a burst of notices may last before the list is read again.
    init(debounce: Duration = .milliseconds(400)) { self.debounce = debounce }

    func candidates(query: String) -> [PullRequestRow] {
        rows.filter { row in
            query.isEmpty || [row.title, row.repository, row.projectTitle, "#\(row.number)", row.headBranch, row.author?.login ?? "", row.labels?.map(\.name).joined(separator: " ") ?? ""]
                .joined(separator: " ").localizedCaseInsensitiveContains(query)
        }
    }

    func selected(query: String) -> [PullRequestRow] {
        candidates(query: query).filter { filter == "All" || $0.status == filter }
    }

    /// "No pull requests" only after a read that succeeded, never in place of an error.
    func showsEmptyState(query: String) -> Bool {
        !loading && failure == nil && selected(query: query).isEmpty
    }

    /// The page is on screen: reads the list, and once more after each burst of Hub's pull request
    /// notices, until the task is cancelled. The visit ends then, though Rust may hold its read for
    /// longer: it waits for no read. The subscription belongs to this visit, so its end ends nothing of
    /// a newer one.
    func show(following realtime: OrbitRealtime,
              page: @escaping @MainActor (_ cursor: String?) async throws -> HubPullRequestPage) async {
        let visit = UUID()
        realtime.subscribe(visit, .init(
            topic: .pullRequests,
            changed: { [weak self] in self?.invalidate(visit, page: page) },
            refused: { [weak self] in self?.refuse($0) }))
        let first = Task { await load(page: page) }
        defer {
            realtime.unsubscribe(visit)
            first.cancel()
            if pendingRead?.visit == visit { dropPendingRead() }
            if noticeRead?.visit == visit {
                noticeRead?.task.cancel()
                noticeRead = nil
            }
        }
        while !Task.isCancelled { try? await Task.sleep(for: .seconds(3600)) }
    }

    /// Hub says pull requests changed. A burst of notices reads the list once, after it settles.
    private func invalidate(_ visit: UUID, page: @escaping @MainActor (_ cursor: String?) async throws -> HubPullRequestPage) {
        dropPendingRead()
        pendingRead = (visit, Task { [weak self, debounce] in
            try? await Task.sleep(for: debounce)
            guard !Task.isCancelled, let self else { return }
            self.noticeRead = self.pendingRead
            self.pendingRead = nil
            await self.load(page: page)
        })
    }

    private func dropPendingRead() {
        pendingRead?.task.cancel()
        pendingRead = nil
    }

    /// Hub refuses this device: shows it over the rows already read, and drops the read that waits. The
    /// answer of one that runs is ignored.
    private func refuse(_ reason: FfiOrbitErrorReason) {
        dropPendingRead()
        request = UUID()
        loading = false
        failure = phoneTasksErrorText(reason: reason).title
    }

    /// Pull to refresh: Hub syncs first, then the list is read. It also lets the follower ask again
    /// after a refusal.
    func refresh(store: CoreStore) async {
        store.realtime.retryAfterAccessRefresh()
        await refresh(hub: { try await store.hubRefreshPullRequests() },
                      page: { try await store.hubPullRequestPage(cursor: $0) })
    }

    /// Reads every page of Hub's open pull requests, following `nextCursor`. Only the newest read
    /// applies; a failed one keeps the rows already shown and shows why.
    func load(page fetch: (_ cursor: String?) async throws -> HubPullRequestPage) async {
        await read(refresh: {}, page: fetch)
    }

    /// Asks Hub to sync, then reads the list, as one request: when Hub refuses the sync, the rows
    /// already shown stay, its error shows and the list is not read.
    func refresh(hub: () async throws -> Void, page fetch: (_ cursor: String?) async throws -> HubPullRequestPage) async {
        await read(refresh: hub, page: fetch)
    }

    private func read(refresh: () async throws -> Void,
                      page fetch: (_ cursor: String?) async throws -> HubPullRequestPage) async {
        let generation = UUID()
        request = generation
        loading = true
        defer { if request == generation && !Task.isCancelled { loading = false } }
        do {
            try await refresh()
            try Task.checkCancellation()
            guard request == generation else { return }
            var cursor: String? = nil
            var result: [PullRequestRow] = []
            var seen = Set<String>()
            var cursors = Set<String>()
            var syncNotice: String? = nil
            while true {
                let page = try await fetch(cursor)
                try Task.checkCancellation()
                guard request == generation else { return }
                result += page.entries.filter { seen.insert($0.id).inserted }
                if let message = page.sync?.notice, !message.isEmpty { syncNotice = message }
                guard let next = page.nextCursor else { break }
                guard cursors.insert(next).inserted else {
                    syncNotice = [syncNotice, "Showing a partial list."].compactMap { $0 }.joined(separator: "\n")
                    break
                }
                cursor = next
            }
            rows = result
            failure = nil
            notice = syncNotice
        } catch {
            guard request == generation && !Task.isCancelled else { return }
            let message = connectionMessage(error)
            failure = message.isEmpty ? "Hub could not list pull requests." : message
        }
    }
}

/// The list's status filter, behind the header's 44pt glass button.
struct PullRequestFilterMenu: View {
    @Bindable var model: WorkspacePullRequests
    let searchQuery: String

    var body: some View {
        let candidates = model.candidates(query: searchQuery)
        Menu {
            Picker("Status", selection: $model.filter) {
                ForEach(["All", "Checks running", "Checks passed", "Checks failed", "Draft"], id: \.self) { option in
                    let label = option == "Checks running" ? "In progress" : option
                    Text("\(label) · \(candidates.filter { option == "All" || $0.status == option }.count)").tag(option)
                }
            }.pickerStyle(.inline)
        } label: { WorkspaceFilterIcon() }
        .accessibilityLabel("Filter pull requests")
    }
}

struct PullRequestRecord: View {
    struct Detail: Decodable {
        struct Check: Decodable {
            let name, status: String
            let description: String?
            let placeholder: Bool?
            let startedAt, completedAt: String?

            var duration: String? { threadElapsed(startedAt, completedAt) }

            var indicator: RecordStatus {
                switch status {
                case "success": .passed
                case "failure": .failed
                case "pending": threadDate(startedAt) == nil ? .queued : .running
                default: .queued
                }
            }

            var stateLabel: String {
                switch status {
                case "success": "Passed"
                case "failure": "Failed"
                case "pending": threadDate(startedAt) == nil ? "Queued" : "Running"
                default: status.replacingOccurrences(of: "-", with: " ").capitalized
                }
            }
        }
        struct Permissions: Decodable { let verdicts: [String]; let comment: Bool?; let inlineComment: Bool? }
        struct Capabilities: Decodable { let review: Permissions; let diff: Bool }
        let title, body: String
        let additions, deletions, changedFiles: Int
        /// The head commit this detail describes. A review on the whole pull request is sent for it.
        let headSha: String?
        let checks: [Check]
        let viewerPermissions: Permissions
        let capabilities: Capabilities
    }
    struct Activity: Decodable {
        struct Comment: Decodable { let id, body, createdAt: String }
        struct Commit: Decodable { let oid, messageHeadline, committedDate: String }
        struct Thread: Decodable {
            let path, side: String?
            let line: UInt32?
            let isOutdated: Bool
            let comments: [Comment]
        }
        let comments: [Comment]
        let reviewThreads: [Thread]
        let overviewThreads: [Thread]?
        let commits: [Commit]
    }
    struct DiffPage: Decodable {
        struct Omitted: Decodable { let path: String }
        let patch: String
        let nextCursor: String?
        let truncated: Bool
        let omittedFileStats: [Omitted]?
    }
    @Environment(\.connTheme) private var theme
    let store: CoreStore
    let row: PullRequestRow
    @State private var section = "Overview"
    @State private var model = PullRequestRecordModel()
    private var detail: Detail? { model.detail }
    private var activity: Activity? { model.activity }
    private var failure: String? { model.failure }
    @State private var checkFilter = "All"
    @State private var attempt = 0
    @State private var review: String?
    @State private var bodyText = ""
    struct FileChange: Identifiable {
        var id: String { patch.path }
        let patch: FfiFilePatch
        let additions: Int
        let deletions: Int

        var kind: String {
            if patch.oldPath == nil || patch.oldPath == "/dev/null" { return "New" }
            if patch.newPath == nil || patch.newPath == "/dev/null" { return "Deleted" }
            return "Edited"
        }

        init(_ patch: FfiFilePatch) {
            self.patch = patch
            additions = patch.lines.count { $0.marker == "+" }
            deletions = patch.lines.count { $0.marker == "-" }
        }

        /// The kind filter that applies to `changes`: a kind the diff no longer has (a new file the
        /// author removed) falls back to every changed file, so no file is left unreachable.
        static func filter(_ selected: String, in changes: [FileChange]) -> String {
            selected == "Changed" || changes.contains { $0.kind == selected } ? selected : "Changed"
        }

        /// The files Code lists under the `selected` kind filter.
        static func visible(_ changes: [FileChange], selected: String) -> [FileChange] {
            let kind = filter(selected, in: changes)
            return changes.filter { kind == "Changed" || $0.kind == kind }
        }
    }
    private var patches: [FileChange]? { model.patches }
    private var revision: PullRequestReviewRevision { model.revision }
    private var omitted: [String] { model.omitted }
    private var truncated: Bool { model.truncated }
    @State private var selectedFile: FileChange?
    @State private var submitting = false

    @State private var fileFilter = "Changed"
    /// The kind filter in effect for the diff on screen.
    private var activeFileFilter: String { FileChange.filter(fileFilter, in: patches ?? []) }

    private var checks: [Detail.Check] { detail?.checks.filter { $0.placeholder != true } ?? [] }
    private var visibleChecks: [Detail.Check] { checks.filter { checkFilter == "All" || $0.stateLabel == checkFilter } }
    private var subtitle: String? {
        switch section {
        case "Checks":
            return "\(checkFilter == "All" ? checks.filter { $0.status == "success" }.count : visibleChecks.count) of \(checks.count) checks \(checkFilter == "All" ? "passed" : checkFilter.lowercased())"
        case "Timeline": return shortAge(row.updatedAt).map { "Updated " + $0 + " ago" }
        case "Code":
            if let patches {
                let count = FileChange.visible(patches, selected: fileFilter).count
                return "\(count) \(activeFileFilter.lowercased()) \(count == 1 ? "file" : "files")"
            }
            return detail.map { "\($0.changedFiles) changed \($0.changedFiles == 1 ? "file" : "files")" }
        default: return nil
        }
    }
    private var canCommentOnFile: Bool {
        detail?.capabilities.review.inlineComment == true &&
        detail?.viewerPermissions.comment == true &&
        detail?.capabilities.review.verdicts.contains("comment") == true &&
        detail?.viewerPermissions.verdicts.contains("comment") == true
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                if let failure { Text(failure); Button("Try again") { attempt += 1 } }
                if let detail {
                    switch section {
                    case "Checks":
                        ForEach(Array(visibleChecks.enumerated()), id: \.offset) { index, check in
                            HStack(spacing: 8) {
                                RecordStatusIndicator(status: check.indicator, failedColor: theme.warning)
                                Text(check.name)
                                Spacer(minLength: 8)
                                Text(check.indicator == .queued ? "—" : check.duration ?? "")
                                    .font(.system(size: 13)).monospacedDigit().foregroundStyle(theme.mutedForeground)
                            }
                            .frame(minHeight: 22).padding(.top, index == 0 ? 0 : 12).padding(.bottom, 12)
                            .overlay(alignment: .bottom) {
                                if index + 1 < visibleChecks.count { Rectangle().fill(theme.border).frame(height: 1) }
                            }
                            .accessibilityElement(children: .combine).accessibilityValue(check.stateLabel)
                        }
                    case "Code":
                        if let patches {
                            ForEach(Array(FileChange.visible(patches, selected: fileFilter).enumerated()), id: \.element.patch.path) { index, change in
                                let path = change.patch.path as NSString
                                Button {
                                    selectedFile = change
                                } label: {
                                    HStack(alignment: .top, spacing: 8) {
                                        ChangedFileIcon(path: change.patch.path).frame(height: 21)
                                        VStack(alignment: .leading, spacing: 4) {
                                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                                Text(path.lastPathComponent)
                                                    .font(.system(size: 16, weight: .medium))
                                                    .frame(maxWidth: .infinity, minHeight: 21, alignment: .leading)
                                                FileLineStats(additions: change.additions, deletions: change.deletions)
                                            }
                                            if !path.deletingLastPathComponent.isEmpty {
                                                Text(path.deletingLastPathComponent)
                                                    .font(.system(size: 13)).foregroundStyle(theme.mutedForeground)
                                                    .frame(minHeight: 17)
                                            }
                                        }
                                    }
                                    .lineLimit(1)
                                    .padding(.top, index == 0 ? 0 : 10).padding(.bottom, 10)
                                    .frame(minHeight: 48, alignment: .top)
                                    .contentShape(Rectangle())
                                }.buttonStyle(.plain).accessibilityIdentifier("pr.file.\(change.patch.path)")
                            }
                            ForEach(omitted, id: \.self) { path in
                                LabeledContent(path, value: "Diff unavailable")
                            }
                            if truncated { Text("Some changes were omitted by the host.").foregroundStyle(theme.mutedForeground) }
                            if patches.isEmpty && omitted.isEmpty && !truncated { Text("No changed files").foregroundStyle(theme.mutedForeground) }
                        } else if failure == nil { ProgressView() }
                    case "Timeline":
                        if let activity {
                            let comments = activity.comments + (activity.reviewThreads + (activity.overviewThreads ?? [])).flatMap(\.comments)
                            let commits = Set(activity.commits.map(\.oid))
                            let events = Dictionary(grouping: comments, by: \.id).values.compactMap(\.first).map { ($0.createdAt, $0.id, $0.body) }
                                + activity.commits.map { ($0.committedDate, $0.oid, $0.messageHeadline) }
                            let sorted = events.sorted { $0.0 < $1.0 }
                            VStack(alignment: .leading, spacing: 0) {
                                TimelineEvent(icon: "pull-request", last: false) {
                                    Text("\(Text(row.author?.login ?? "Someone").bold()) opened \(row.isDraft ? "a draft pull request" : "the pull request").")
                                }
                                .accessibilityElement(children: .combine).accessibilityIdentifier("pr.timeline.opened")
                                ForEach(sorted, id: \.1) { event in
                                    TimelineEvent(icon: commits.contains(event.1) ? "branch" : "comment-text", last: false) {
                                        MarkdownView(source: event.2, recordStyle: true)
                                        if let age = shortAge(event.0) { TimelineAge(text: age + " ago") }
                                    }
                                    .accessibilityElement(children: .combine).accessibilityIdentifier("pr.timeline.event")
                                }
                                TimelineEvent(icon: "clock", last: true) {
                                    Text(row.status).bold()
                                    if let age = shortAge(row.updatedAt) { TimelineAge(text: age + " ago") }
                                }
                            }
                        } else if failure == nil { ProgressView() }
                    default:
                        RecordHeading(title: row.title) {
                            RecordField(icon: "folder", label: "Repository", value: row.repository)
                            if let author = row.author { RecordField(icon: "users", label: "Author", value: [author.login, shortAge(row.updatedAt).map { $0 + " ago" }].compactMap { $0 }.joined(separator: " · ")) }
                            RecordField(icon: "branch", label: "Branch", value: "\(row.headBranch) → \(row.baseBranch)")
                            RecordFieldRow(icon: "trend-up", label: "Changes") {
                                RecordLineStats(added: Double(detail.additions), removed: Double(detail.deletions))
                            }
                        }
                        MarkdownView(source: detail.body, recordStyle: true)
                            .padding(.top, 13)
                        let verdicts = detail.viewerPermissions.verdicts.filter { detail.capabilities.review.verdicts.contains($0) }
                        if !verdicts.isEmpty {
                            Menu("Review") {
                                ForEach(verdicts, id: \.self) { verdict in
                                    Button(verdict.replacingOccurrences(of: "-", with: " ").capitalized) { review = verdict }
                                }
                            }.disabled(submitting)
                        }
                    }
                } else if failure == nil { ProgressView() }
            }
            .font(.system(size: 14))
            .foregroundStyle(theme.foreground)
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 20).padding(.top, 28).padding(.bottom, 100)
        }
        .background(theme.background)
        .modifier(RecordChrome(title: section == "Overview" ? "Pull request #\(row.number)" : section,
                               subtitle: subtitle,
                               tabs: [("Overview", "file-text"), ("Checks", "check-circle"), ("Timeline", "clock")]
                                  + (detail?.capabilities.diff == true ? [("Code", "code")] : []),
                               selection: section) { section = $0 })
        // A new diff without the selected kind drops the selection, so the menu shows the files listed.
        .onChange(of: patches.map { Set($0.map(\.kind)) }) { _, _ in fileFilter = activeFileFilter }
        .toolbar {
            if section == "Checks" || (section == "Code" && Set(patches?.map(\.kind) ?? []).count > 1) {
                ToolbarItem(placement: .topBarTrailing) {
                    Menu {
                        if section == "Checks" {
                            Picker("Filter checks", selection: $checkFilter) {
                                ForEach(["All"] + Set(checks.map(\.stateLabel)).sorted(), id: \.self) { key in
                                    Text("\(key) · \(checks.filter { key == "All" || $0.stateLabel == key }.count)").tag(key)
                                }
                            }
                        } else {
                            Picker("Filter files", selection: $fileFilter) {
                                ForEach(["Changed"] + Set(patches?.map(\.kind) ?? []).sorted(), id: \.self) { key in
                                    Text("\(key) · \(patches?.filter { key == "Changed" || $0.kind == key }.count ?? 0)").tag(key)
                                }
                            }
                        }
                    } label: { WorkspaceFilterIcon() }
                    .accessibilityLabel(section == "Checks" ? "Filter checks" : "Filter files")
                }.sharedBackgroundVisibility(.hidden)
            }
        }
        .navigationDestination(isPresented: Binding(get: { selectedFile != nil }, set: { if !$0 { selectedFile = nil } })) {
            if let file = selectedFile {
                ReviewFileView(store: store, row: row, file: file, head: revision.commentHead, canComment: canCommentOnFile)
            }
        }
        .alert("Submit review", isPresented: Binding(get: { review != nil }, set: { if !$0 { review = nil } })) {
            TextField("Comment", text: $bodyText)
            Button("Cancel", role: .cancel) {}
            Button("Submit") {
                guard let verdict = review else { return }
                submitting = true
                let body = HubReviewBody.verdict(verdict, body: bodyText, head: revision.verdictHead)
                Task {
                    defer { submitting = false }
                    do {
                        try await store.hubSubmitReview(row, body)
                        bodyText = ""
                        attempt += 1
                    } catch { model.failure = connectionMessage(error) }
                }
            }
        }
        .task(id: "\(section)-\(attempt)") {
            await model.load(section: section, hub: .init(
                detail: { try await store.hubPullRequestView(row, view: "detail", as: Detail.self) },
                evict: { try await store.hubRefreshPullRequests(of: row) },
                diff: { try await store.hubPullRequestView(row, view: "diff", cursor: $0, as: DiffPage.self) },
                activity: { try await store.hubPullRequestView(row, view: "activity", as: Activity.self) }))
        }
    }
}

/// What a pull request record has read from Hub. The view runs one load per section and cancels
/// it when the section changes; a cancelled load changes nothing, so only the section on screen
/// can replace the detail or drop the diff.
@MainActor
@Observable
final class PullRequestRecordModel {
    /// Hub's reads for one pull request.
    struct Hub {
        let detail: @MainActor () async throws -> PullRequestRecord.Detail
        /// Drops Hub's cached views, so the next reads are fresh.
        let evict: @MainActor () async throws -> Void
        let diff: @MainActor (_ cursor: String?) async throws -> PullRequestRecord.DiffPage
        let activity: @MainActor () async throws -> PullRequestRecord.Activity
    }

    private(set) var detail: PullRequestRecord.Detail?
    private(set) var activity: PullRequestRecord.Activity?
    private(set) var patches: [PullRequestRecord.FileChange]?
    private(set) var omitted: [String] = []
    private(set) var truncated = false
    /// Which head commit the diff on screen, and the last diff read, belong to.
    private(set) var revision = PullRequestReviewRevision()
    var failure: String?

    func load(section: String, hub: Hub) async {
        failure = nil
        do {
            if detail == nil || section == "Overview" {
                let loaded = try await hub.detail()
                try Task.checkCancellation()
                detail = loaded
                // New commits make the diff stale: Code reads it again before any comment.
                if revision.detailLoaded(head: loaded.headSha) {
                    patches = nil
                    omitted = []
                    truncated = false
                }
            }
            if section == "Code" && patches == nil {
                var latest: PullRequestRecord.Detail?
                let diff = try await PullRequestDiffLoad.load(
                    evict: hub.evict,
                    head: {
                        let fresh = try await hub.detail()
                        latest = fresh
                        return fresh.headSha
                    },
                    page: hub.diff)
                let (changes, paths) = await Task.detached {
                    let parsed = diff.patches.flatMap { parseFilePatches(patch: $0) }
                    return (parsed.map(PullRequestRecord.FileChange.init), parsed.map(\.path))
                }.value
                try Task.checkCancellation()
                if let latest { detail = latest }
                omitted = diff.omitted.subtracting(paths).sorted()
                truncated = diff.truncated
                revision.diffLoaded(head: diff.head)
                patches = changes
            }
            if section == "Timeline" {
                let loaded = try await hub.activity()
                try Task.checkCancellation()
                activity = loaded
            }
        } catch { if !Task.isCancelled { failure = connectionMessage(error) } }
    }
}

private struct ReviewFileView: View {
    let store: CoreStore
    let row: PullRequestRow
    let file: PullRequestRecord.FileChange
    /// The head commit `file` was read for; comments are sent for it, and none without it.
    let head: String?
    let canComment: Bool
    @State private var line: FfiPatchLine?
    @State private var draft = ""
    @State private var sending = false
    @State private var comments: [String: [String]] = [:]
    @State private var revision = 0
    @State private var error: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading) {
                if let error, line == nil { Text(error).foregroundStyle(.secondary) }
                PatchBody(patch: file.patch, comments: comments, comment: canComment && head?.isEmpty == false ? { line = $0 } : nil)
            }
        }
        .task(id: revision) {
            do {
                let activity = try await store.hubPullRequestView(row, view: "activity", as: PullRequestRecord.Activity.self)
                try Task.checkCancellation()
                var anchored: [String: [String]] = [:]
                for thread in activity.reviewThreads where !thread.isOutdated {
                    guard let line = thread.line, let side = thread.side,
                          thread.path == HubReviewBody.reviewPath(file.patch) || (side == "left" && thread.path == file.patch.oldPath) else { continue }
                    anchored[side + String(line), default: []] += thread.comments.map(\.body)
                }
                comments = anchored
            } catch { if !Task.isCancelled { self.error = connectionMessage(error) } }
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
                            .disabled(sending || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }.interactiveDismissDisabled(!draft.isEmpty || sending)
        }
    }

    private func submit() async {
        guard !sending, let line, let head,
              let review = HubReviewBody.lineComment(draft, on: line, in: file.patch, head: head) else { return }
        sending = true
        defer { sending = false }
        do {
            try await store.hubSubmitReview(row, review)
            revision += 1
            self.line = nil
            draft = ""
            error = nil
        } catch { self.error = connectionMessage(error) }
    }
}

/// `FileStats`: +additions and −deletions 5pt apart, each hidden at zero; 14pt unless set.
private struct FileLineStats: View {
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

/// One `ios-pr-timeline` item: a 16pt muted glyph (2pt down), 12pt gap, 22pt below, and a 1pt
/// line from under the glyph to the next item.
private struct TimelineEvent<Content: View>: View {
    let icon: String
    let last: Bool
    @ViewBuilder let content: Content
    @Environment(\.connTheme) private var theme

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            ThreadGlyph(name: icon, size: 16)
                .foregroundStyle(theme.mutedForeground)
                .padding(.top, 2)
            VStack(alignment: .leading, spacing: 0) { content }
                .lineHeight(.exact(points: RecordRow.lineHeight))
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.bottom, 22)
        .overlay(alignment: .topLeading) {
            if !last {
                Rectangle().fill(theme.border).frame(width: 1)
                    .padding(.top, 22).padding(.bottom, 3).padding(.leading, 7)
            }
        }
    }
}

private struct TimelineAge: View {
    let text: String
    @Environment(\.connTheme) private var theme

    var body: some View {
        Text(text).font(.system(size: 11.67)).foregroundStyle(theme.mutedForeground)
    }
}

private func shortAge(_ timestamp: String?) -> String? {
    guard let date = threadDate(timestamp) else { return nil }
    let seconds = max(0, Int(-date.timeIntervalSinceNow))
    if seconds < 60 { return "\(seconds)s" }
    if seconds < 3600 { return "\(seconds / 60)m" }
    if seconds < 86400 { return "\(seconds / 3600)h" }
    return "\(seconds / 86400)d"
}

private struct ChangedFileIcon: View {
    let path: String
    @Environment(\.colorScheme) private var scheme
    @Environment(\.connTheme) private var theme

    var body: some View {
        let ext = (path as NSString).pathExtension.lowercased()
        let icon: (String, UInt32, UInt32)? = switch ext {
        case "php": ("php", 0x693acf, 0x9d6afb)
        case "vue": ("vue", 0x199f43, 0x5ecc71)
        case "ts", "mts", "cts": ("typescript", 0x1a85d4, 0x69b1ff)
        case "tsx", "jsx": ("react", 0x1ca1c7, 0x68cdf2)
        case "js", "cjs", "mjs": ("javascript", 0xd5a910, 0xffd452)
        case "json", "swift", "html": (ext, 0xd47628, 0xffa359)
        case "rs": ("rust", 0xd47628, 0xffa359)
        case "md": ("markdown", 0x199f43, 0x5ecc71)
        case "py": ("python", 0x1a85d4, 0x69b1ff)
        case "css": ("css", 0x693acf, 0x9d6afb)
        default: nil
        }
        Group {
            if let icon {
                Image("file-" + icon.0).resizable().scaledToFit()
                    .foregroundStyle(Color(rgbHex: scheme == .dark ? icon.2 : icon.1))
            } else { ThreadGlyph(name: "file-text", size: 18).foregroundStyle(theme.mutedForeground) }
        }.frame(width: 18, height: 18).accessibilityHidden(true)
    }
}
