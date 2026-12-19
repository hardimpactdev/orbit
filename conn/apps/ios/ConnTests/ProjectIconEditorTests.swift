import XCTest
@testable import Conn

/// The Hub Project icon editor (`ProjectIconEditorModel`, `ProjectIconEditSession`) and its store
/// side (`CoreStore` as `ProjectIconWriting`, conn-ffi `ConnSession.writeProjectIcon` and
/// `editableProjectIcons`). They need the app target (DesignKit), so they run on the
/// maintainer's Mac (6Z-2); the Foundation-only model also runs in CI
/// (`scripts/test_project_icon_editor.py`).
@MainActor
final class ProjectIconEditorTests: XCTestCase {
    private let acme = ProjectIconTarget(slug: "acme", name: "Acme", icon: .emoji("🚀"), revision: 4)

    // MARK: - Set, clear and cancel

    func testSaveWritesTheDraftAtTheConfirmedRevision() async {
        let writer = FakeWriter(acme)
        writer.answers = [.written(.lucide(name: "rocket", tone: .sky), revision: 5)]
        let model = ProjectIconEditorModel(acme, writer: writer)
        model.draft.kind = .lucide
        model.draft.lucideName = "rocket"
        model.draft.tone = .sky
        await model.save()
        XCTAssertEqual(writer.writes, [Write(slug: "acme", icon: .lucide(name: "rocket", tone: .sky), revision: 4)])
        XCTAssertEqual(model.session.phase, .saved)
        XCTAssertEqual(model.session.revision, 5)
    }

    func testEmojiAndMonogramDraftsSaveAsTyped() async {
        let writer = FakeWriter(acme)
        writer.answers = [.written(.monogram("Q7", tone: .lime), revision: 5)]
        let model = ProjectIconEditorModel(acme, writer: writer)
        model.draft.kind = .monogram
        model.draft.monogramText = " Q7 "
        model.draft.tone = .lime
        await model.save()
        XCTAssertEqual(writer.writes.last?.icon, .monogram("Q7", tone: .lime))

        let emoji = ProjectIconEditorModel(acme, writer: writer)
        emoji.draft.kind = .emoji
        emoji.draft.emoji = "🚀🚀"
        XCTAssertEqual(emoji.draft.problem, .notOneEmoji)
        await emoji.save()
        XCTAssertEqual(writer.writes.count, 1, "an invalid draft sends nothing")
    }

    func testClearSendsNoIconAndAdvancesTheRevision() async {
        let writer = FakeWriter(acme)
        writer.answers = [.written(nil, revision: 5)]
        let model = ProjectIconEditorModel(acme, writer: writer)
        await model.clear()
        XCTAssertEqual(writer.writes, [Write(slug: "acme", icon: nil, revision: 4)])
        XCTAssertNil(model.session.current)
        XCTAssertEqual(model.session.revision, 5)
        XCTAssertEqual(model.session.phase, .saved)
    }

    func testCancelSendsNothingAndDropsAnAnswerInFlight() async {
        let writer = FakeWriter(acme)
        let idle = ProjectIconEditorModel(acme, writer: writer)
        idle.cancel()
        await idle.save()
        XCTAssertTrue(writer.writes.isEmpty)

        writer.answers = [.written(.emoji("🧪"), revision: 5)]
        let model = ProjectIconEditorModel(acme, writer: writer)
        writer.onWrite = { model.cancel() }
        await model.clear()
        XCTAssertEqual(model.session.phase, .closed)
        XCTAssertEqual(model.session.current, .emoji("🚀"), "a cancelled editor applies nothing")
    }

    // MARK: - Conflict

    func testConflictShowsTheHubsLatestAndWaitsForADeliberateSave() async {
        let writer = FakeWriter(acme)
        let latest = ProjectIconTarget(slug: "acme", name: "Acme", icon: .monogram("AB", tone: .red), revision: 7)
        writer.answers = [.conflict(currentRevision: 7)]
        writer.onWrite = { writer.target = latest }
        let model = ProjectIconEditorModel(acme, writer: writer)
        model.draft.kind = .emoji
        model.draft.emoji = "🧪"
        await model.save()
        XCTAssertEqual(writer.writes.count, 1, "a conflict is never resent")
        XCTAssertEqual(model.session.phase, .conflict)
        XCTAssertEqual(model.session.current, latest.icon)
        XCTAssertEqual(model.session.revision, 7)
        XCTAssertEqual(model.draft.emoji, "🧪", "the user's draft stays to save again")

        writer.answers = [.written(.emoji("🧪"), revision: 8)]
        await model.save()
        XCTAssertEqual(writer.writes.map(\.revision), [4, 7])
        XCTAssertEqual(model.session.phase, .saved)
    }

    // MARK: - Stale and delayed answers

    func testAnOlderAttemptsAnswerAndAnOlderReadChangeNothing() {
        var session = ProjectIconEditSession(acme)
        let first = session.clear()!
        session.finish(first, .conflict(currentRevision: 6))
        session.rebase(onto: ProjectIconTarget(slug: "acme", name: "Acme", icon: nil, revision: 6))
        let second = session.save()!
        XCTAssertFalse(session.finish(first, .written(.emoji("🚀"), revision: 9)), "the first attempt is over")
        XCTAssertEqual(session.phase, .saving)
        session.finish(second, .written(nil, revision: 7))
        XCTAssertNil(session.current)
        XCTAssertEqual(session.revision, 7)

        var reread = ProjectIconEditSession(acme)
        let failed = reread.save()!
        reread.finish(failed, .failed("Orbit can't be reached."))
        reread.rebase(onto: ProjectIconTarget(slug: "acme", name: "Acme", icon: .emoji("🐢"), revision: 3))
        XCTAssertEqual(reread.revision, 4, "a delayed read never moves the revision back")
        XCTAssertEqual(reread.current, .emoji("🚀"))
        XCTAssertTrue(reread.canSave, "a failed save may be retried by the user")
        reread.rebase(onto: nil)
        XCTAssertFalse(reread.canSave, "not once the Project is no longer editable")
        XCTAssertNil(reread.clear())
    }

    // MARK: - Sign-out and account switch

    func testSignOutDuringAWriteClosesTheEditorAndAppliesNothing() async {
        let writer = FakeWriter(acme)
        writer.answers = [.written(nil, revision: 5)]
        let model = ProjectIconEditorModel(acme, writer: writer)
        writer.onWrite = { writer.projectIconScope += 1 }
        await model.clear()
        XCTAssertEqual(model.session.phase, .closed)
        XCTAssertEqual(model.session.current, .emoji("🚀"))
        await model.save()
        XCTAssertEqual(writer.writes.count, 1)
    }

    func testStoreSignOutMovesTheEditScopeAndOffersNothing() {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        XCTAssertNil(store.editableProjectIcon(slug: "acme"), "no confirmed live read, nothing editable")
        XCTAssertNil(store.editableProjectIcon(slug: ""))
        let model = ProjectIconEditorModel(acme, writer: store)
        let before = store.projectIconScope
        store.disconnect()
        XCTAssertNotEqual(store.projectIconScope, before)
        model.scopeChanged()
        XCTAssertEqual(model.session.phase, .closed)
    }

    // MARK: - conn-ffi

    func testSessionOffersNoEditBeforeALiveConfirmedRead() async throws {
        let session = try ConnSession(gatewayUrl: "https://127.0.0.1:1", cacheDirectory: nil, listener: NullListener())
        XCTAssertTrue(session.editableProjectIcons().isEmpty)
        do {
            _ = try await session.writeProjectIcon(slug: "acme", icon: nil, expectedIconRevision: nil)
            XCTFail("a write without a revision is refused before sending")
        } catch FfiError.InvalidInput {
        } catch {
            XCTFail("unexpected \(error)")
        }
        session.signOut()
        XCTAssertTrue(session.editableProjectIcons().isEmpty)
    }

    func testIconsCrossTheBindingsUnchanged() {
        let icons: [ProjectIconChoice] = [
            .lucide(name: "git-branch", tone: .sky), .emoji("🚀"), .monogram("Q7", tone: .rose),
        ]
        for icon in icons { XCTAssertEqual(ProjectIconChoice(icon.ffi), icon) }
        for tone in ProjectIconTone.allCases {
            XCTAssertEqual(ProjectIconTone(FfiOrbitProjectIconColor(tone)), tone)
        }
        let target = ProjectIconTarget(FfiOrbitSyncProject(
            id: 7, slug: "acme", name: "Acme", icon: .emoji(emoji: "🚀"), iconRevision: 4))
        XCTAssertEqual(target, acme)
    }

    func testPreviewUsesTheSharedFaceRules() {
        XCTAssertEqual(
            acme.identity(.lucide(name: "rocket", tone: .sky)).icon,
            ProjectIconGlyph(orbitProjectIconFace(name: "Acme", slug: "acme", icon: .lucide(name: "rocket", color: .sky))))
        XCTAssertEqual(acme.identity(nil), acme.defaultIdentity)
        XCTAssertEqual(
            acme.defaultIdentity.icon,
            ProjectIconGlyph(orbitProjectIconFace(name: "Acme", slug: "acme", icon: nil)))
        let model = ProjectIconEditorModel(
            ProjectIconTarget(slug: "acme", name: "Acme", icon: nil, revision: 0), writer: FakeWriter(nil))
        guard case let .monogram(text, color) = orbitProjectIconFace(name: "Acme", slug: "acme", icon: nil) else {
            return XCTFail("expected the default monogram")
        }
        XCTAssertEqual(model.draft.monogramText, text, "a first edit starts from the default letters")
        XCTAssertEqual(model.draft.tone, ProjectIconTone(color))
    }
}

private struct Write: Equatable {
    let slug: String
    let icon: ProjectIconChoice?
    let revision: Int64
}

@MainActor
private final class FakeWriter: ProjectIconWriting {
    var projectIconScope: UInt64 = 0
    var target: ProjectIconTarget?
    var writes: [Write] = []
    var answers: [ProjectIconSaveResult] = []
    var onWrite: (() -> Void)?

    init(_ target: ProjectIconTarget?) { self.target = target }

    func editableProjectIcon(slug: String) -> ProjectIconTarget? { target }

    func writeProjectIcon(slug: String, icon: ProjectIconChoice?, expectedRevision: Int64) async -> ProjectIconSaveResult {
        writes.append(Write(slug: slug, icon: icon, revision: expectedRevision))
        onWrite?()
        return answers.isEmpty ? .failed("unexpected write") : answers.removeFirst()
    }
}

private final class NullListener: SessionListener, @unchecked Sendable {
    func onState(state: FfiSessionState) {}
    func onSave(session: FfiSavedSession?) {}
    func onShellChanged(connectionId: UInt64) {}
    func onThread(connectionId: UInt64, snapshot: FfiThreadSnapshot) {}
    func onError(message: String) {}
    func onProvidersChanged() {}
    func onThreadDeleted(connectionId: UInt64, threadId: String) {}
}
