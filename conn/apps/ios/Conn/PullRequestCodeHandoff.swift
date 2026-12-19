import Foundation

/// A hosted pull request panel's request to show one pull request's code natively:
/// `connPanel.postMessage({action: "openPullRequestCode", ...})`.
///
/// The action name and payload match Desktop's (`6F-4`), so one hosted panel works on Mac and
/// iPhone. The payload is narrow and fully typed: an unknown key, a wrong type, a non-positive
/// number or line, or a short, upper-case or otherwise partial revision is refused, never
/// approximated. The page learns only whether Conn opened the code; it is given no workspace,
/// session or credential, and nothing here provisions one.
struct PullRequestCodeHandoff: Hashable, Identifiable, Sendable {
    static let action = "openPullRequestCode"

    enum Side: String, Hashable, Sendable { case left, right }

    /// What is wrong with a handoff message, worded for the page.
    struct Invalid: Error, Equatable {
        let detail: String
        init(_ detail: String) { self.detail = detail }
    }

    /// `owner/name`.
    let repository: String
    let number: Int
    /// The exact comparison the panel showed. The native review reads and writes only this pair.
    let revision: PullRequestRevision
    let environmentId: String?
    let host: String?
    /// `PullRequestRef.expectedAccountId`: the source-control account (e.g. the GitHub user id)
    /// the panel saw the pull request as. It goes into the Station reference, and Station refuses
    /// a different signed-in account on `host`.
    let expectedAccountId: String?
    /// Where to open: a file (and the name it had on the base), a line on a side.
    let path: String?
    let oldPath: String?
    let line: Int?
    let side: Side?
    /// The panel's own scroll position when it asked, kept for the return.
    let scrollTop: Double?

    var id: String { "\(environmentId ?? "")|\(host ?? "")|\(repository)|\(number)|\(revision.baseSha)|\(revision.headSha)|\(path ?? "")|\(line ?? 0)" }

    private static let keys: Set<String> = [
        "action", "repository", "number", "baseSha", "headSha", "environmentId", "host",
        "expectedAccountId", "path", "oldPath", "line", "side", "scrollTop",
    ]

    /// Whether a bridge message is a handoff rather than a fetch: it names an `action`.
    static func isHandoff(_ body: Any) -> Bool {
        (body as? [String: Any])?["action"] != nil
    }

    /// Reads a handoff message, or says what is wrong with it.
    static func parse(_ body: Any) throws -> PullRequestCodeHandoff {
        guard let object = body as? [String: Any] else { throw Invalid("send an object") }
        guard object["action"] as? String == action else { throw Invalid("unknown action") }
        if let extra = object.keys.filter({ !keys.contains($0) }).sorted().first {
            throw Invalid("\(extra) is not part of \(action)")
        }
        guard let repository = object["repository"] as? String, isRepository(repository) else {
            throw Invalid("repository must be owner/name")
        }
        guard let number = positiveInteger(object["number"]) else {
            throw Invalid("number must be a positive integer")
        }
        guard let revision = PullRequestRevision(baseSha: object["baseSha"] as? String, headSha: object["headSha"] as? String) else {
            throw Invalid("baseSha and headSha must both be full lowercase commit ids")
        }
        let environmentId = try optionalText(object, "environmentId")
        let host = try optionalText(object, "host")
        let expectedAccountId = try optionalText(object, "expectedAccountId")
        let path = try optionalText(object, "path")
        let oldPath = try optionalText(object, "oldPath")
        var line: Int?
        if let raw = object["line"], !(raw is NSNull) {
            guard let value = positiveInteger(raw) else { throw Invalid("line must be a positive integer") }
            line = value
        }
        var side: Side?
        if let raw = object["side"], !(raw is NSNull) {
            guard let text = raw as? String, let value = Side(rawValue: text) else {
                throw Invalid("side must be left or right")
            }
            side = value
        }
        if (line != nil || side != nil || oldPath != nil) && path == nil {
            throw Invalid("line, side and oldPath need a path")
        }
        var scrollTop: Double?
        if let raw = object["scrollTop"], !(raw is NSNull) {
            guard let number = raw as? NSNumber, !isBoolean(number), number.doubleValue.isFinite, number.doubleValue >= 0 else {
                throw Invalid("scrollTop must be a non-negative number")
            }
            scrollTop = number.doubleValue
        }
        return PullRequestCodeHandoff(
            repository: repository, number: number, revision: revision, environmentId: environmentId,
            host: host, expectedAccountId: expectedAccountId, path: path, oldPath: oldPath, line: line,
            side: side, scrollTop: scrollTop
        )
    }

    private static func isRepository(_ text: String) -> Bool {
        let parts = text.split(separator: "/", omittingEmptySubsequences: false)
        return parts.count == 2 && parts.allSatisfy { part in
            !part.isEmpty && part != "." && part != ".."
                && part.unicodeScalars.allSatisfy { CharacterSet.alphanumerics.contains($0) || "-_.".unicodeScalars.contains($0) }
        }
    }

    private static func isBoolean(_ number: NSNumber) -> Bool {
        CFGetTypeID(number) == CFBooleanGetTypeID()
    }

    private static func positiveInteger(_ raw: Any?) -> Int? {
        guard let number = raw as? NSNumber, !isBoolean(number) else { return nil }
        let value = number.doubleValue
        guard value.isFinite, value >= 1, value <= Double(Int32.max), value.rounded() == value else { return nil }
        return number.intValue
    }

    private static func optionalText(_ object: [String: Any], _ key: String) throws -> String? {
        guard let raw = object[key], !(raw is NSNull) else { return nil }
        guard let text = raw as? String else { throw Invalid("\(key) must be a string") }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 4096 else { throw Invalid("\(key) must not be empty") }
        return trimmed
    }
}
