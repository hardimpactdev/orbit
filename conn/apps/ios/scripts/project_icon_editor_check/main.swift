// Exercises Conn/ProjectIconEditor.swift on its own, without DesignKit, the app target or the
// generated bindings:
//
//     xcrun swiftc -swift-version 6 ../../Conn/ProjectIconStyle.swift ../../Conn/ProjectIconEditor.swift \
//         main.swift -o project-icon-editor-check
//
// test_project_icon_editor.py builds and runs it; it exits non-zero after listing every failing
// case. ConnTests/ProjectIconEditorTests.swift covers the same model through the app target.
import Foundation

var failures: [String] = []
@MainActor func expect<T: Equatable>(_ actual: T, _ expected: T, _ what: String) {
    if actual != expected { failures.append("\(what): got \(actual), want \(expected)") }
}

// MARK: - Draft validation (docs/openapi.json `ProjectIcon`)

expect(ProjectIconDraft.isLucideName("git-branch"), true, "kebab-case Lucide name")
expect(ProjectIconDraft.isLucideName("Rocket"), false, "uppercase Lucide name")
expect(ProjectIconDraft.isLucideName("a--b"), false, "empty Lucide segment")
expect(ProjectIconDraft.isLucideName(String(repeating: "a", count: 65)), false, "Lucide name over 64 bytes")
expect(ProjectIconDraft.isOneEmoji("🚀"), true, "one emoji")
expect(ProjectIconDraft.isOneEmoji("👩‍💻"), true, "a ZWJ sequence is one grapheme")
expect(ProjectIconDraft.isOneEmoji("🚀🚀"), false, "two emoji")
expect(ProjectIconDraft.isOneEmoji("a"), false, "a letter")
expect(ProjectIconDraft.isOneEmoji("1"), false, "a bare digit")

var draft = ProjectIconDraft(nil, fallbackTone: .rose, fallbackMonogram: "AC")
expect(draft.choice, .success(.lucide(name: "folder", tone: .rose)), "a new draft starts from the name's tone")
draft.kind = .monogram
expect(draft.choice, .success(.monogram("AC", tone: .rose)), "and the name's letters")
draft.monogramText = "  q7 "
expect(draft.choice, .success(.monogram("q7", tone: .rose)), "monogram text is trimmed, kept as typed")
draft.monogramText = "ABC"
expect(draft.problem, .monogramTooLong, "three letters")
draft.monogramText = " "
expect(draft.problem, .emptyMonogram, "blank letters")
draft.kind = .emoji
expect(draft.problem, .emptyEmoji, "no emoji yet")
draft.emoji = "ok"
expect(draft.problem, .notOneEmoji, "text is not an emoji")
draft.emoji = "🧪"
expect(draft.choice, .success(.emoji("🧪")), "emoji")

let seeded = ProjectIconDraft(.lucide(name: "git-branch", tone: .sky))
expect(seeded.kind, .lucide, "seeded kind")
expect(seeded.lucideChoices.first, "git-branch", "a Hub name outside the offered set stays pickable")
expect(ProjectIconDraft(.emoji("🚀")).kind, .emoji, "seeded emoji")
expect(ProjectIconDraft(.monogram("Q7", tone: .lime)).monogramText, "Q7", "seeded letters")

// MARK: - Edit session

let acme = ProjectIconTarget(slug: "acme", name: "Acme", icon: .emoji("🚀"), revision: 4)
var session = ProjectIconEditSession(acme)
session.draft.kind = .lucide
session.draft.lucideName = "rocket"
let first = session.save()
expect(first?.expectedRevision, 4, "a save names the confirmed revision")
expect(first?.icon, .lucide(name: "rocket", tone: .blue), "a save sends the draft")
expect(session.save(), nil, "one write at a time")
expect(session.clear(), nil, "no clear while a write runs")
expect(session.finish(first!, .conflict(currentRevision: 5)), true, "the answer to the latest attempt applies")
expect(session.phase, .conflict, "conflict")
session.rebase(onto: ProjectIconTarget(slug: "acme", name: "Acme", icon: .emoji("🧪"), revision: 5))
expect(session.revision, 5, "the Hub's latest revision")
expect(session.current, .emoji("🧪"), "the Hub's latest icon")
expect(session.phase, .conflict, "a conflict waits for the user")
session.rebase(onto: ProjectIconTarget(slug: "acme", name: "Acme", icon: .emoji("🚀"), revision: 4))
expect(session.revision, 5, "an older read never moves the revision back")
expect(session.current, .emoji("🧪"), "nor brings an older icon back")

let second = session.save()!
expect(second.expectedRevision, 5, "the deliberate re-save names the new revision")
expect(session.finish(first!, .written(.emoji("🚀"), revision: 9)), false, "an older attempt's answer is dropped")
expect(session.phase, .saving, "still saving")
expect(session.finish(second, .written(.lucide(name: "rocket", tone: .blue), revision: 6)), true, "written")
expect(session.phase, .saved, "saved")
expect(session.revision, 6, "the written revision")

var clearing = ProjectIconEditSession(acme)
let clear = clearing.clear()!
expect(clear.icon, nil, "a clear sends no icon (an explicit null)")
expect(clear.expectedRevision, 4, "a clear names the revision too")
clearing.finish(clear, .written(nil, revision: 5))
expect(clearing.current, nil, "cleared")
expect(clearing.revision, 5, "a clear advances the revision")

var noIcon = ProjectIconEditSession(ProjectIconTarget(slug: "beta", name: "", icon: nil, revision: 0))
expect(noIcon.clear(), nil, "nothing to clear")

var cancelled = ProjectIconEditSession(acme)
let inFlight = cancelled.save()!
cancelled.close()
expect(cancelled.finish(inFlight, .written(.emoji("🚀"), revision: 5)), false, "an answer after cancel is dropped")
expect(cancelled.phase, .closed, "cancelled stays closed")
expect(cancelled.save(), nil, "a closed editor sends nothing")

var withdrawn = ProjectIconEditSession(acme)
let refused = withdrawn.save()!
withdrawn.finish(refused, .failed("no"))
expect(withdrawn.canSave, true, "a failed edit may be retried by the user")
withdrawn.rebase(onto: nil)
expect(withdrawn.canSave, false, "but not once the Hub no longer offers the Project")
expect(withdrawn.save(), nil, "a withdrawn Project is sent nothing")
expect(withdrawn.phase, .failed("This Project's icon can't be edited right now."), "a withdrawn Project says so")

// MARK: - Editor model over a fake writer

@MainActor final class FakeWriter: ProjectIconWriting {
    var projectIconScope: UInt64 = 0
    var target: ProjectIconTarget?
    var writes: [(String, ProjectIconChoice?, Int64)] = []
    var answers: [ProjectIconSaveResult] = []
    var onWrite: (() -> Void)?

    init(_ target: ProjectIconTarget?) { self.target = target }

    func editableProjectIcon(slug: String) -> ProjectIconTarget? { target }

    func writeProjectIcon(slug: String, icon: ProjectIconChoice?, expectedRevision: Int64) async -> ProjectIconSaveResult {
        writes.append((slug, icon, expectedRevision))
        onWrite?()
        return answers.isEmpty ? .failed("unexpected write") : answers.removeFirst()
    }
}

let writer = FakeWriter(acme)
writer.answers = [.conflict(currentRevision: 7)]
writer.onWrite = { writer.target = ProjectIconTarget(slug: "acme", name: "Acme", icon: .monogram("AB", tone: .red), revision: 7) }
let model = ProjectIconEditorModel(acme, writer: writer, fallbackTone: .blue, fallbackMonogram: "AC")
model.draft.kind = .monogram
await model.save()
expect(writer.writes.count, 1, "a conflict is never resent")
expect(model.session.phase, .conflict, "the editor shows the conflict")
expect(model.session.current, .monogram("AB", tone: .red), "and the Hub's latest icon")
expect(model.session.revision, 7, "and its revision")
writer.answers = [.written(.monogram("AC", tone: .blue), revision: 8)]
await model.save()
expect(writer.writes.count, 2, "the user's re-save")
expect(writer.writes.last?.2, 7, "names the Hub's latest revision")
expect(model.session.phase, .saved, "saved")

let signingOut = FakeWriter(acme)
signingOut.answers = [.written(nil, revision: 5)]
let stale = ProjectIconEditorModel(acme, writer: signingOut, fallbackTone: .blue, fallbackMonogram: "AC")
signingOut.onWrite = { signingOut.projectIconScope += 1 }
await stale.clear()
expect(stale.session.phase, .closed, "an answer after a sign-out closes the editor")
expect(stale.session.current, .emoji("🚀"), "and applies nothing")
await stale.save()
expect(signingOut.writes.count, 1, "nothing more is sent")

let switched = FakeWriter(acme)
let before = ProjectIconEditorModel(acme, writer: switched, fallbackTone: .blue, fallbackMonogram: "AC")
switched.projectIconScope += 1
before.scopeChanged()
expect(before.session.phase, .closed, "an account switch closes an open editor")
await before.clear()
expect(switched.writes.count, 0, "an editor from the old scope sends nothing")

if failures.isEmpty {
    print("project icon editor: all cases passed")
} else {
    for failure in failures { print("FAIL \(failure)") }
    exit(1)
}
