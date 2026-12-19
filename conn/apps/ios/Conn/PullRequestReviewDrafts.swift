import Foundation
import Observation

/// Which review a draft comment belongs to: one account on one environment, one pull request,
/// and the exact comparison the reviewer saw. Another base or head is another review, so a moved
/// pull request never inherits (or relocates) comments placed on the old diff.
struct PullRequestReviewKey: Hashable, Codable, Sendable {
    let account: String
    let environment: String
    let host: String
    let repository: String
    let number: Int
    let revision: PullRequestRevision

    init(account: String?, environment: String, host: String?, repository: String, number: Int, revision: PullRequestRevision) {
        self.account = account ?? ""
        self.environment = environment
        self.host = (host ?? "").lowercased()
        self.repository = repository.lowercased()
        self.number = number
        self.revision = revision
    }

    /// The same pull request for the same account and environment, at any revision.
    func samePullRequest(_ other: PullRequestReviewKey) -> Bool {
        account == other.account && environment == other.environment && host == other.host
            && repository == other.repository && number == other.number
    }
}

/// A comment endpoint as the shared Rust mapper placed it (`PullRequestReviewPosition`).
struct PullRequestReviewPosition: Hashable, Codable, Sendable {
    enum Kind: String, Codable, Sendable { case added, deleted, context }
    let kind: Kind
    let oldLine: Int?
    let newLine: Int?
    /// `left` or `right`; only context lines carry one.
    let side: String?

    var payload: [String: Any] {
        var object: [String: Any] = ["kind": kind.rawValue]
        if let oldLine { object["oldLine"] = oldLine }
        if let newLine { object["newLine"] = newLine }
        if let side { object["side"] = side }
        return object
    }

    /// The `PatchBody` note key: `left<old line>` or `right<new line>`.
    var anchor: String? {
        switch kind {
        case .added: newLine.map { "right\($0)" }
        case .deleted: oldLine.map { "left\($0)" }
        case .context: side == "left" ? oldLine.map { "left\($0)" } : newLine.map { "right\($0)" }
        }
    }

    var lineLabel: String {
        switch kind {
        case .added: "line \(newLine ?? 0)"
        case .deleted: "removed line \(oldLine ?? 0)"
        case .context: side == "left" ? "base line \(oldLine ?? 0)" : "line \(newLine ?? 0)"
        }
    }
}

/// One pending review comment, already mapped by the shared Rust coordinates.
struct PullRequestDraftComment: Hashable, Codable, Identifiable, Sendable {
    var id = UUID()
    let path: String
    let oldPath: String?
    let position: PullRequestReviewPosition
    let startPosition: PullRequestReviewPosition?
    let body: String

    /// Station's review comment (`PullRequestReviewComment`).
    var payload: [String: Any] {
        var object: [String: Any] = ["path": path, "position": position.payload, "body": body]
        if let oldPath, oldPath != path { object["oldPath"] = oldPath }
        if let startPosition { object["startPosition"] = startPosition.payload }
        return object
    }
}

/// The pending review comments on this iPhone, per review key, kept across refreshes, failed
/// submissions and app launches. Comments go only on confirmed submission or explicit discard.
@MainActor
@Observable
final class PullRequestReviewDrafts {
    static let shared = PullRequestReviewDrafts(defaults: .standard)

    private struct Entry: Codable {
        let key: PullRequestReviewKey
        let comments: [PullRequestDraftComment]
    }

    private(set) var drafts: [PullRequestReviewKey: [PullRequestDraftComment]] = [:]
    @ObservationIgnored private let defaults: UserDefaults?
    @ObservationIgnored private let storageKey: String

    /// `defaults` `nil` keeps drafts in memory only (tests).
    init(defaults: UserDefaults?, storageKey: String = "pullRequests.reviewDrafts.v1") {
        self.defaults = defaults
        self.storageKey = storageKey
        if let data = defaults?.data(forKey: storageKey),
           let entries = try? JSONDecoder().decode([Entry].self, from: data) {
            for entry in entries where !entry.comments.isEmpty { drafts[entry.key] = entry.comments }
        }
    }

    func comments(for key: PullRequestReviewKey) -> [PullRequestDraftComment] { drafts[key] ?? [] }

    /// Draft notes for `PatchBody`, keyed like the anchored threads, for one file.
    func notes(for key: PullRequestReviewKey, path: String) -> [String: [String]] {
        var notes: [String: [String]] = [:]
        for comment in comments(for: key) where comment.path == path || comment.oldPath == path {
            guard let anchor = comment.position.anchor else { continue }
            notes[anchor, default: []].append("Draft: " + comment.body)
        }
        return notes
    }

    /// Drafts on the same pull request at another base or head: they cannot be submitted.
    func stale(for key: PullRequestReviewKey) -> [PullRequestReviewKey] {
        drafts.keys.filter { $0 != key && $0.samePullRequest(key) && !(drafts[$0] ?? []).isEmpty }
            .sorted { ($0.revision.headSha, $0.revision.baseSha) < ($1.revision.headSha, $1.revision.baseSha) }
    }

    func add(_ comment: PullRequestDraftComment, to key: PullRequestReviewKey) {
        drafts[key, default: []].append(comment)
        save()
    }

    func remove(_ id: PullRequestDraftComment.ID, from key: PullRequestReviewKey) {
        drafts[key]?.removeAll { $0.id == id }
        if drafts[key]?.isEmpty == true { drafts[key] = nil }
        save()
    }

    /// The reviewer chose to throw these drafts away.
    func discard(_ key: PullRequestReviewKey) {
        drafts[key] = nil
        save()
    }

    /// Submits the review for `key` with every draft comment, in one call. It is refused,
    /// keeping every draft, when `current` (the pull request's base and head now) is not the
    /// revision the comments were placed on. A failed `send` keeps every draft too; only a
    /// confirmed submission clears the comments it carried.
    func submit(_ key: PullRequestReviewKey, current: PullRequestRevision?, verdict: String, body: String,
                send: @MainActor ([[String: Any]]) async throws -> Void) async throws {
        guard let current else { throw PullRequestReviewError.unpinned }
        guard current == key.revision else { throw PullRequestReviewError.moved }
        let submitted = comments(for: key)
        if verdict != "approve" && submitted.isEmpty && body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            throw PullRequestReviewError.empty
        }
        try await send(submitted.map(\.payload))
        let sent = Set(submitted.map(\.id))
        drafts[key]?.removeAll { sent.contains($0.id) }
        if drafts[key]?.isEmpty == true { drafts[key] = nil }
        save()
    }

    private func save() {
        guard let defaults else { return }
        let entries = drafts.filter { !$0.value.isEmpty }.map { Entry(key: $0.key, comments: $0.value) }
        if entries.isEmpty {
            defaults.removeObject(forKey: storageKey)
        } else if let data = try? JSONEncoder().encode(entries) {
            defaults.set(data, forKey: storageKey)
        }
    }
}
