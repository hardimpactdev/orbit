import Foundation
import Observation

// The Hub Project icon editor's state, without SwiftUI, DesignKit or the generated bindings, so
// `scripts/project_icon_editor_check` builds it with `ProjectIconStyle.swift` and the host Swift
// compiler alone. `ProjectIconEditorSheet.swift` draws it; `CoreStore` writes through conn-ffi's
// `ConnSession.writeProjectIcon` (`ProjectIconWriting`). Nothing here stores an icon: what the
// app shows is always the Hub's answer, read back with `refreshProjectIdentity`.

/// The three kinds of Hub Project icon.
enum ProjectIconKind: String, CaseIterable, Hashable, Sendable {
    case lucide, emoji, monogram

    var title: String {
        switch self {
        case .lucide: "Symbol"
        case .emoji: "Emoji"
        case .monogram: "Letters"
        }
    }
}

/// A Project icon exactly as the Hub stores it (`FfiOrbitProjectIcon`; `ProjectIcon` in
/// docs/openapi.json).
enum ProjectIconChoice: Hashable, Sendable {
    case lucide(name: String, tone: ProjectIconTone)
    case emoji(String)
    case monogram(String, tone: ProjectIconTone)

    /// What the icon slot draws for it. A monogram keeps its text and tone as written, as the
    /// shared `project_icon_face` does for a Hub monogram.
    var iconGlyph: ProjectIconGlyph {
        switch self {
        case let .lucide(name, tone): .symbol(ProjectIconStyle.symbol(lucide: name), tone)
        case let .emoji(emoji): .emoji(emoji)
        case let .monogram(text, tone): .monogram(text, tone)
        }
    }
}

/// Why a draft cannot be saved yet. The Hub validates again; these catch what it would refuse.
enum ProjectIconDraftProblem: Error, Equatable, Sendable {
    case invalidLucideName
    case emptyEmoji
    case notOneEmoji
    case emptyMonogram
    case monogramTooLong

    var message: String {
        switch self {
        case .invalidLucideName: "Pick a symbol."
        case .emptyEmoji: "Enter an emoji."
        case .notOneEmoji: "Use a single emoji."
        case .emptyMonogram: "Enter one or two characters."
        case .monogramTooLong: "Use at most two characters."
        }
    }
}

/// What the editor's fields hold. Each kind keeps its own field, so switching kinds and back
/// loses nothing; the symbol and the letters share one tone.
struct ProjectIconDraft: Hashable, Sendable {
    /// The Lucide names the editor offers: those `ProjectIconStyle.symbol` draws, so the preview
    /// matches Desktop. A Hub icon with another name keeps it (`lucideChoices`).
    static let lucideNames = [
        "folder", "rocket", "code", "terminal", "server", "database", "smartphone", "globe", "book",
        "flask-conical", "palette", "lightbulb", "users", "building", "house", "star", "heart", "zap",
        "coffee", "briefcase",
    ]

    var kind: ProjectIconKind
    var lucideName: String
    var emoji: String
    var monogramText: String
    var tone: ProjectIconTone

    /// A draft starting from `current`, the Hub's icon (`nil` when it has none): `fallback` is the
    /// tone the shared rules give the Project's name, used until the user picks one.
    init(_ current: ProjectIconChoice?, fallbackTone: ProjectIconTone = .blue, fallbackMonogram: String = "") {
        kind = .lucide
        lucideName = "folder"
        emoji = ""
        monogramText = fallbackMonogram
        tone = fallbackTone
        switch current {
        case nil: break
        case let .lucide(name, tone):
            lucideName = name
            self.tone = tone
        case let .emoji(emoji):
            kind = .emoji
            self.emoji = emoji
        case let .monogram(text, tone):
            kind = .monogram
            monogramText = text
            self.tone = tone
        }
    }

    /// The symbols to pick from: the offered names, with the current one first if it is not one.
    var lucideChoices: [String] {
        Self.lucideNames.contains(lucideName) || !Self.isLucideName(lucideName)
            ? Self.lucideNames : [lucideName] + Self.lucideNames
    }

    /// The icon this draft saves, or why it cannot.
    var choice: Result<ProjectIconChoice, ProjectIconDraftProblem> {
        switch kind {
        case .lucide:
            guard Self.isLucideName(lucideName) else { return .failure(.invalidLucideName) }
            return .success(.lucide(name: lucideName, tone: tone))
        case .emoji:
            let text = emoji.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { return .failure(.emptyEmoji) }
            guard Self.isOneEmoji(text) else { return .failure(.notOneEmoji) }
            return .success(.emoji(text))
        case .monogram:
            let text = monogramText.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { return .failure(.emptyMonogram) }
            guard text.count <= 2 else { return .failure(.monogramTooLong) }
            return .success(.monogram(text, tone: tone))
        }
    }

    var problem: ProjectIconDraftProblem? {
        if case let .failure(problem) = choice { return problem }
        return nil
    }

    /// `^[a-z0-9]+(-[a-z0-9]+)*$`, at most 64 bytes.
    static func isLucideName(_ name: String) -> Bool {
        guard !name.isEmpty, name.utf8.count <= 64 else { return false }
        let parts = name.split(separator: "-", omittingEmptySubsequences: false)
        return parts.allSatisfy { part in
            !part.isEmpty && part.unicodeScalars.allSatisfy { ("a"..."z").contains($0) || ("0"..."9").contains($0) }
        }
    }

    /// One grapheme cluster of at most 64 bytes that draws as an emoji (a bare digit, `#` or `*`
    /// does not).
    static func isOneEmoji(_ text: String) -> Bool {
        guard text.count == 1, text.utf8.count <= 64 else { return false }
        return text.unicodeScalars.contains { scalar in
            scalar.properties.isEmojiPresentation || (scalar.properties.isEmoji && scalar.value > 0x7F)
        }
    }
}

/// A Hub Project whose icon may be edited: its icon and the `icon_revision` a live
/// `project-sync` read confirmed for it (conn-ffi `ConnSession.editableProjectIcons`). A Project
/// with no confirmed revision is never one, so no edit names a guessed revision.
struct ProjectIconTarget: Hashable, Sendable {
    let slug: String
    let name: String
    let icon: ProjectIconChoice?
    let revision: Int64
}

/// What one icon write came to, after the store read the Hub's answer back.
enum ProjectIconSaveResult: Equatable, Sendable {
    /// The Hub took it: its icon now (`nil` after a clear) and the revision the next write names.
    case written(ProjectIconChoice?, revision: Int64)
    /// `409 project.icon_revision_conflict`: someone else changed the icon. Nothing was written
    /// and nothing is resent.
    case conflict(currentRevision: Int64?)
    /// Signed out, or another account or Hub, while it ran: its answer is not this editor's.
    case superseded
    /// Refused or unreachable.
    case failed(String)
}

/// One editor's state: the Hub icon and revision it edits from, the draft, and the write in
/// flight. Each write is an attempt; an answer to any but the latest, or one that lands after
/// the editor closed, changes nothing. The revision only moves forward.
struct ProjectIconEditSession: Sendable {
    enum Phase: Equatable, Sendable {
        case editing
        case saving
        /// The Hub refused the revision this editor named. The Hub's latest icon is shown once
        /// read; the user saves again deliberately.
        case conflict
        case failed(String)
        /// The Hub took the write.
        case saved
        /// Cancelled, signed out or superseded: nothing more is sent or applied.
        case closed
    }

    struct Request: Equatable, Sendable {
        let attempt: UInt64
        /// `nil` clears the icon (an explicit JSON `null` on the wire).
        let icon: ProjectIconChoice?
        let expectedRevision: Int64
    }

    let slug: String
    let name: String
    private(set) var current: ProjectIconChoice?
    private(set) var revision: Int64
    private(set) var phase: Phase = .editing
    var draft: ProjectIconDraft
    private var attempt: UInt64 = 0
    /// The Hub no longer offers this Project for editing: nothing more is sent.
    private(set) var withdrawn = false

    init(_ target: ProjectIconTarget, fallbackTone: ProjectIconTone = .blue, fallbackMonogram: String = "") {
        slug = target.slug
        name = target.name
        current = target.icon
        revision = target.revision
        draft = ProjectIconDraft(target.icon, fallbackTone: fallbackTone, fallbackMonogram: fallbackMonogram)
    }

    var isOpen: Bool { phase != .closed && phase != .saved }
    var canWrite: Bool { isOpen && phase != .saving && !withdrawn }
    var canSave: Bool { canWrite && draft.problem == nil }
    var canClear: Bool { canWrite && current != nil }

    /// Starts writing the draft, if it is valid and nothing is in flight.
    mutating func save() -> Request? {
        guard canSave, case let .success(icon) = draft.choice else { return nil }
        return begin(icon)
    }

    /// Starts clearing the icon back to the Project's default, if it has one.
    mutating func clear() -> Request? {
        guard canClear else { return nil }
        return begin(nil)
    }

    private mutating func begin(_ icon: ProjectIconChoice?) -> Request {
        attempt &+= 1
        phase = .saving
        return Request(attempt: attempt, icon: icon, expectedRevision: revision)
    }

    /// Applies the answer to `request`. Returns `false`, changing nothing, for an answer to an
    /// older attempt or one that lands after the editor closed.
    @discardableResult
    mutating func finish(_ request: Request, _ result: ProjectIconSaveResult) -> Bool {
        guard phase == .saving, request.attempt == attempt else { return false }
        switch result {
        case let .written(icon, revision):
            if revision >= self.revision {
                current = icon
                self.revision = revision
            }
            phase = .saved
        case .conflict:
            phase = .conflict
        case .superseded:
            close()
        case let .failed(message):
            phase = .failed(message)
        }
        return true
    }

    /// Takes the Hub's latest icon and revision, read after a conflict or failure. A read older
    /// than the revision this editor holds is ignored, and `nil` (the Project is no longer
    /// editable: signed out, unfiled or withdrawn) ends the editor's writes.
    mutating func rebase(onto target: ProjectIconTarget?) {
        guard isOpen, phase != .saving else { return }
        guard let target, target.slug == slug else {
            phase = .failed("This Project's icon can't be edited right now.")
            withdrawn = true
            attempt &+= 1
            return
        }
        guard target.revision >= revision else { return }
        current = target.icon
        revision = target.revision
    }

    /// Cancelled or dismissed: any answer still in flight is dropped.
    mutating func close() {
        attempt &+= 1
        phase = .closed
    }
}

/// Where the editor writes: `CoreStore`, through conn-ffi. A write returns once the Hub's answer
/// was read back (`refreshProjectIdentity`), so `editableProjectIcon` then names the Hub's
/// latest icon and revision.
@MainActor
protocol ProjectIconWriting: AnyObject {
    /// Moves on at each sign-out and account or Hub switch: edits begun before belong to the
    /// previous scope.
    var projectIconScope: UInt64 { get }
    func editableProjectIcon(slug: String) -> ProjectIconTarget?
    func writeProjectIcon(slug: String, icon: ProjectIconChoice?, expectedRevision: Int64) async -> ProjectIconSaveResult
}

/// The open editor: one session, written through `writer`. A conflict reads the Hub's latest
/// icon and waits for the user to save again; it never resends.
@MainActor
@Observable
final class ProjectIconEditorModel {
    private(set) var session: ProjectIconEditSession
    @ObservationIgnored private weak var writer: (any ProjectIconWriting)?
    @ObservationIgnored private let scope: UInt64

    init(
        _ target: ProjectIconTarget, writer: any ProjectIconWriting,
        fallbackTone: ProjectIconTone, fallbackMonogram: String
    ) {
        session = ProjectIconEditSession(target, fallbackTone: fallbackTone, fallbackMonogram: fallbackMonogram)
        self.writer = writer
        scope = writer.projectIconScope
    }

    var draft: ProjectIconDraft {
        get { session.draft }
        set { if session.canWrite { session.draft = newValue } }
    }

    /// Whether the editor still belongs to the scope it opened in.
    var inScope: Bool { writer?.projectIconScope == scope }

    func save() async {
        guard inScope else { return session.close() }
        guard let request = session.save() else { return }
        await run(request)
    }

    func clear() async {
        guard inScope else { return session.close() }
        guard let request = session.clear() else { return }
        await run(request)
    }

    func cancel() {
        session.close()
    }

    /// The store's scope moved (sign-out, account or Hub switch): close.
    func scopeChanged() {
        if !inScope { session.close() }
    }

    private func run(_ request: ProjectIconEditSession.Request) async {
        guard let writer else { return session.close() }
        let result = await writer.writeProjectIcon(
            slug: session.slug, icon: request.icon, expectedRevision: request.expectedRevision)
        guard inScope else { return session.close() }
        guard session.finish(request, result) else { return }
        switch result {
        case .conflict, .failed:
            session.rebase(onto: writer.editableProjectIcon(slug: session.slug))
        case .written, .superseded:
            break
        }
    }
}

/// The store's edit scope: moves on at each sign-out and account or Hub switch.
struct ProjectIconWriteScope: Sendable {
    private(set) var epoch: UInt64 = 0

    mutating func invalidate() {
        epoch &+= 1
    }
}
