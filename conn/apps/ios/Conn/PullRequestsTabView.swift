import Observation
import SwiftUI

struct PullRequestRow: Codable, Identifiable, Hashable {
    let projectId, projectTitle, host, repository, title, url, headBranch, baseBranch: String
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
    var hubProject: String { projectSlug ?? projectId }
    var ref: [String: Any] {
        ["projectId": projectId, "host": host, "repository": repository, "number": number]
    }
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

private struct HubPullRequestPage: Decodable {
    struct SyncStatus: Decodable {
        let notice: String?
    }
    let entries: [PullRequestRow]
    let nextCursor: String?
    let truncated: Bool
    let sync: SyncStatus?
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
                if let notice = model.notice { Text(notice).foregroundStyle(theme.mutedForeground).padding() }
                if !model.loading && model.notice == nil && selected.isEmpty {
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
                        ProjectListRow(project: .title(row.projectTitle), status: .dot(statusDot(row)), title: row.title) {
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
        .onReceive(NotificationCenter.default.publisher(for: .orbitPullRequestsChanged)) { _ in
            Task { await model.load(store: store) }
        }
        .refreshable {
            await store.hubRefreshPullRequests()
            await model.load(store: store)
        }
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
    private(set) var rowsGeneration = UUID()
    private var request = UUID()
    var notice: String?
    var loading = true
    var filter = "All"

    func candidates(query: String) -> [PullRequestRow] {
        rows.filter { row in
            query.isEmpty || [row.title, row.repository, row.projectTitle, "#\(row.number)", row.headBranch, row.author?.login ?? "", row.labels?.map(\.name).joined(separator: " ") ?? ""]
                .joined(separator: " ").localizedCaseInsensitiveContains(query)
        }
    }

    func selected(query: String) -> [PullRequestRow] {
        candidates(query: query).filter { filter == "All" || $0.status == filter }
    }

    func load(store: CoreStore) async {
        let generation = UUID()
        request = generation
        loading = true
        defer { if request == generation && !Task.isCancelled { loading = false } }
        do {
            var cursor: String? = nil
            var result: [PullRequestRow] = []
            var seen = Set<String>()
            var seenCursors = Set<String>()
            var syncNotice: String? = nil
            while true {
                let page = try await store.hubListPullRequests(
                    state: "open",
                    limit: 50,
                    cursor: cursor,
                    as: HubPullRequestPage.self
                )
                try Task.checkCancellation()
                guard request == generation else { return }
                result += page.entries.filter { seen.insert($0.id).inserted }
                if let message = page.sync?.notice, !message.isEmpty {
                    syncNotice = message
                }
                guard page.truncated, let next = page.nextCursor, seenCursors.insert(next).inserted else { break }
                cursor = next
            }
            rows = result
            rowsGeneration = generation
            notice = syncNotice
            loading = false
        } catch {
            if request == generation && !Task.isCancelled { notice = error.localizedDescription }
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
        struct Permissions: Decodable {
            let verdicts: [String]
            let comment: Bool?
            let inlineComment: Bool?

            init(from decoder: Decoder) throws {
                enum Keys: String, CodingKey { case verdicts, comment, inlineComment }
                let container = try decoder.container(keyedBy: Keys.self)
                // Station lists verdicts it does not know as `null`.
                verdicts = try container.decode([String?].self, forKey: .verdicts).compactMap { $0 }
                comment = try container.decodeIfPresent(Bool.self, forKey: .comment)
                inlineComment = try container.decodeIfPresent(Bool.self, forKey: .inlineComment)
            }
        }
        struct Capabilities: Decodable { let review: Permissions; let diff: Bool }
        let title, body: String
        let additions, deletions, changedFiles: Int
        let checks: [Check]
        let viewerPermissions: Permissions
        let capabilities: Capabilities
        /// The comparison Station reports; diff reads and reviews are pinned to it.
        let baseSha: String?
        let headSha: String?

        var revision: PullRequestRevision? { PullRequestRevision(baseSha: baseSha, headSha: headSha) }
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
    @Environment(\.connTheme) private var theme
    let store: CoreStore
    let row: PullRequestRow
    @State private var section = "Overview"
    @State private var detail: Detail?
    /// The Station pull request reference (`PullRequestRef`) every read and write uses.
    @State private var reference: [String: Any]?
    @State private var activity: Activity?
    @State private var failure: String?
    @State private var checkFilter = "All"
    @State private var attempt = 0
    @State private var reviewing = false
    typealias FileChange = PullRequestFileChange
    @State private var patches: [FileChange]?
    /// The comparison `patches` shows. A changed base or head reloads the diff, never mixes it.
    @State private var diffRevision: PullRequestRevision?
    @State private var selectedFile: FileChange?
    @State private var omitted: [String] = []
    @State private var canReadOmitted = false
    @State private var truncated = false
    private var drafts: PullRequestReviewDrafts { .shared }
    /// The review pending drafts belong to: the comparison the diff showed, else Station's now.
    private var reviewKey: PullRequestReviewKey? {
        (diffRevision ?? detail?.revision).map { store.reviewKey(row, revision: $0) }
    }

    @State private var fileFilter = "Changed"

    private var checks: [Detail.Check] { detail?.checks.filter { $0.placeholder != true } ?? [] }
    private var visibleChecks: [Detail.Check] { checks.filter { checkFilter == "All" || $0.stateLabel == checkFilter } }
    private var subtitle: String? {
        switch section {
        case "Checks":
            return "\(checkFilter == "All" ? checks.filter { $0.status == "success" }.count : visibleChecks.count) of \(checks.count) checks \(checkFilter == "All" ? "passed" : checkFilter.lowercased())"
        case "Timeline": return shortAge(row.updatedAt).map { "Updated " + $0 + " ago" }
        case "Code":
            if let patches {
                let count = patches.filter { fileFilter == "Changed" || $0.kind == fileFilter }.count
                return "\(count) \(fileFilter.lowercased()) \(count == 1 ? "file" : "files")"
            }
            return detail.map { "\($0.changedFiles) changed \($0.changedFiles == 1 ? "file" : "files")" }
        default: return nil
        }
    }
    private var canCommentOnFile: Bool { detail?.canCommentInline == true }
    private var verdicts: [String] { detail?.allowedVerdicts ?? [] }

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
                        if let reviewKey {
                            PendingReviewNotice(key: reviewKey, canReview: !verdicts.isEmpty && reference != nil) { reviewing = true }
                        }
                        if let patches {
                            ForEach(Array(patches.filter { fileFilter == "Changed" || $0.kind == fileFilter }.enumerated()), id: \.element.patch.path) { index, change in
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
                                if canReadOmitted {
                                    if let reference, let diffRevision {
                                        NavigationLink(path) { OmittedPatch(store: store, row: row, reference: reference, revision: diffRevision, path: path, canComment: canCommentOnFile, verdicts: verdicts) { attempt += 1 } }
                                    }
                                } else { LabeledContent(path, value: "Diff unavailable") }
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
                        if !detail.allowedVerdicts.isEmpty && reference != nil && detail.revision != nil {
                            let count = reviewKey.map { drafts.comments(for: $0).count } ?? 0
                            Button(count == 0 ? "Review" : "Review (\(count))") { reviewing = true }
                                .accessibilityIdentifier("pr.review.open")
                                .padding(.top, 13)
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
            if let file = selectedFile, let reference {
                ReviewFileView(store: store, row: row, reference: reference, file: file, canComment: canCommentOnFile,
                               verdicts: verdicts) { attempt += 1 }
            }
        }
        .sheet(isPresented: $reviewing) {
            if let reference, let reviewKey {
                PullRequestReviewSheet(store: store, row: row, reference: reference, key: reviewKey,
                                       verdicts: verdicts) { attempt += 1 }
            }
        }
        .task(id: "\(section)-\(attempt)") {
            failure = nil
            do {
                let station = StationPullRequest(store: store, row: row)
                let reference: [String: Any]
                if let known = self.reference { reference = known } else {
                    reference = try await station.reference()
                    self.reference = reference
                }
                if detail == nil || section == "Overview" || section == "Code" {
                    detail = try await station.detail(reference)
                }
                if section == "Code" {
                    guard let revision = detail?.revision else { throw PullRequestReviewError.unpinned }
                    if patches == nil || diffRevision != revision {
                        patches = nil
                        selectedFile = nil
                        let diff = try await station.diff(reference, revision: revision)
                        omitted = diff.omitted
                        canReadOmitted = diff.canReadOmitted
                        truncated = diff.truncated
                        diffRevision = diff.revision
                        patches = diff.files
                    }
                }
                if section == "Timeline" {
                    activity = try await store.hubShowPullRequestView(
                        project: row.projectSlug,
                        repository: row.repository,
                        host: row.host,
                        number: row.number,
                        view: "activity",
                        as: Activity.self
                    )
                }
            } catch { if !Task.isCancelled { failure = error.localizedDescription } }
        }
    }
}

private struct OmittedPatch: View {
    let store: CoreStore
    let row: PullRequestRow
    let reference: [String: Any]
    let revision: PullRequestRevision
    let path: String
    let canComment: Bool
    let verdicts: [String]
    var onSubmitted: () -> Void = {}
    @State private var change: PullRequestRecord.FileChange?
    @State private var error: String?

    var body: some View {
        Group {
            if let change {
                ReviewFileView(store: store, row: row, reference: reference, file: change, canComment: canComment,
                               verdicts: verdicts, onSubmitted: onSubmitted)
            }
            else if let error { Text(error) }
            else { ProgressView() }
        }
        .navigationTitle(path)
        .toolbar(.hidden, for: .bottomBar)
        .task {
            do {
                change = try await StationPullRequest(store: store, row: row).file(reference, path: path, revision: revision)
                if change == nil { error = "No diff available" }
            } catch { self.error = error.localizedDescription }
        }
    }
}

/// Pending draft comments of this review, and any left on an earlier base or head. Those cannot
/// be submitted (the comparison they were placed on is gone) and are never moved to the new
/// diff; the reviewer keeps them to copy from or discards them.
struct PendingReviewNotice: View {
    let key: PullRequestReviewKey
    let canReview: Bool
    let review: () -> Void
    @Environment(\.connTheme) private var theme
    @State private var confirmDiscard: PullRequestReviewKey?
    private var drafts: PullRequestReviewDrafts { .shared }

    var body: some View {
        let count = drafts.comments(for: key).count
        let stale = drafts.stale(for: key)
        VStack(alignment: .leading, spacing: 8) {
            if count > 0 && canReview {
                Button("Review · \(count) pending \(count == 1 ? "comment" : "comments")", action: review)
                    .accessibilityIdentifier("pr.review.pending")
            }
            ForEach(stale, id: \.self) { old in
                let n = drafts.comments(for: old).count
                VStack(alignment: .leading, spacing: 4) {
                    Text("\(n) draft \(n == 1 ? "comment was" : "comments were") written on an earlier base or head (\(String(old.revision.baseSha.prefix(7)))…\(String(old.revision.headSha.prefix(7)))). They cannot be submitted to the new changes.")
                        .foregroundStyle(theme.mutedForeground)
                    ForEach(drafts.comments(for: old)) { comment in
                        Text("\((comment.path as NSString).lastPathComponent) · \(comment.position.lineLabel): \(comment.body)")
                            .font(.system(size: 13)).foregroundStyle(theme.mutedForeground).lineLimit(3)
                            .textSelection(.enabled)
                    }
                    Button("Discard old drafts", role: .destructive) { confirmDiscard = old }
                        .accessibilityIdentifier("pr.review.discardStale")
                }
                .accessibilityIdentifier("pr.review.stale")
            }
        }
        .padding(.bottom, count > 0 || !stale.isEmpty ? 16 : 0)
        .confirmationDialog("Discard these drafts?", isPresented: Binding(get: { confirmDiscard != nil }, set: { if !$0 { confirmDiscard = nil } }),
                            titleVisibility: .visible) {
            Button("Discard", role: .destructive) { if let old = confirmDiscard { drafts.discard(old) } }
        }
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
