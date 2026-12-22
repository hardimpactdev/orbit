import UniformTypeIdentifiers
import XCTest
@testable import Conn

final class ComposerIdentityTests: XCTestCase {
    private func opus(version: String?, hint: String? = nil, pin: String? = nil) -> FfiModelPickerRow {
        FfiModelPickerRow(instanceId: "claude-work", model: pin ?? "opus", label: "Opus",
                          version: version, updateHint: hint, subtitle: pin ?? "", controls: [],
                          isDefault: pin == nil, isLegacy: pin != nil, selected: pin == nil)
    }

    private func picker(_ row: FfiModelPickerRow) -> FfiModelPicker {
        let section = FfiModelPickerSection(instanceId: row.instanceId, driver: "claudeAgent", label: "Claude",
                                            collapsible: true, collapsed: false, modelCount: 1, models: [row])
        return FfiModelPicker(loaded: true, selectedDriver: section.driver, selectedLabel: row.label,
                              selectedVersion: row.version, selectedUpdateHint: row.updateHint,
                              editingRow: row, sections: [section], hasPending: false)
    }

    @MainActor
    func testModelChipAndTouchDetailsFollowExecutionThroughCatalogRefresh() {
        let hint = "5.6 available — update CLI"
        let initial = picker(opus(version: "5.5", hint: hint))
        var row = initial.sections[0].models[0]
        row.selected = false
        var draft = ModelPickerDraft()
        draft.choose(row)
        XCTAssertEqual(draft.pending?.instanceId, "claude-work")
        XCTAssertEqual(draft.pending?.model, "opus")
        XCTAssertEqual(row.details, [hint])
        XCTAssertEqual(row.accessibilityLabel, "Opus 5.5, 5.6 available — update CLI")

        let report = "claude-opus-5-5"
        let before = ComposerModel(picker: initial, fallback: "opus", executedModel: report)
        XCTAssertEqual(before.driver, "claudeAgent")
        XCTAssertEqual(before.title, "Opus")
        XCTAssertEqual(before.version, "5.5")
        XCTAssertEqual(before.accessibilityLabel, "Model, Opus 5.5, Running claude-opus-5-5, 5.6 available — update CLI")
        let refreshed = picker(opus(version: "5.6"))
        let after = ComposerModel(picker: refreshed, fallback: "opus", executedModel: report)
        XCTAssertNotEqual(before, after)
        XCTAssertEqual(after.version, "5.6")
        XCTAssertEqual(after.runningDetail, "Running claude-opus-5-5")
        XCTAssertEqual(after.runningDetail, ComposerModel.runningDetail(report))
        XCTAssertEqual(after.accessibilityLabel, "Model, Opus 5.6, Running claude-opus-5-5")
        XCTAssertNil(after.updateHint)
        let unreported = ComposerModel(picker: refreshed, fallback: "opus", executedModel: nil)
        XCTAssertNil(unreported.runningDetail)
        XCTAssertEqual(unreported.accessibilityLabel, "Model, Opus 5.6")
    }

    @MainActor
    func testTappingCheckedFamilyPreservesAppliedAndPendingPins() {
        let family = opus(version: "5.6")
        var draft = ModelPickerDraft()
        draft.choose(family)
        XCTAssertNil(draft.pending)

        var release = opus(version: "5.6", pin: "claude-opus-5-6")
        release.isLegacy = false
        draft.query = "5.6"
        draft.choose(release)
        let speed = FfiModelControl(id: "fastMode", label: "Fast", values: ["false", "true"],
                                    labels: ["Off", "On"], current: "false", toggle: true)
        draft.set(speed, to: "true", for: release)
        draft.choose(family)
        XCTAssertEqual(draft.pending?.model, "claude-opus-5-6")
        XCTAssertEqual(draft.pending?.instanceId, "claude-work")
        XCTAssertEqual(draft.optionChanges, ["fastMode": "true"])
    }

    @MainActor
    func testSearchResultKeepsItsConcreteActionWhenReturningToSettings() throws {
        let family = opus(version: "5.6")
        var search = opus(version: "5.5", pin: "claude-opus-5-5")
        let speed = FfiModelControl(id: "fastMode", label: "Fast", values: ["false", "true"],
                                    labels: ["Off", "On"], current: "false", toggle: true)
        var draft = ModelPickerDraft()
        draft.set(speed, to: "true", for: family)
        draft.query = "5.5"
        draft.choose(search)
        let pending = try XCTUnwrap(draft.pending)
        XCTAssertEqual(pending.instanceId, family.instanceId)
        XCTAssertEqual(pending.model, "claude-opus-5-5")
        XCTAssertTrue(draft.query.isEmpty)
        XCTAssertTrue(draft.optionChanges.isEmpty)
        XCTAssertEqual(search.accessibilityLabel, "Opus 5.5, claude-opus-5-5")

        search.selected = true
        draft.set(speed, to: "true", for: search)
        XCTAssertEqual(draft.pending?.model, "claude-opus-5-5")
        XCTAssertEqual(draft.optionChanges, ["fastMode": "true"])
        var settings = picker(family)
        settings.editingRow = search
        settings.hasPending = true
        XCTAssertEqual(ComposerModel(picker: settings, fallback: nil, executedModel: nil).version, "5.6")
    }

    @MainActor
    func testMissingVersionAndOlderPeerNeverImplyAnExecution() {
        let unversioned = opus(version: nil)
        XCTAssertEqual(unversioned.accessibilityLabel, "Opus")
        let chip = ComposerModel(picker: picker(unversioned), fallback: "claude-opus-5-5", executedModel: nil)
        XCTAssertNil(chip.version)
        XCTAssertEqual(chip.accessibilityLabel, "Model, Opus")
        let older = ComposerModel(picker: nil, fallback: "native-v1", executedModel: nil)
        XCTAssertEqual(older.title, "native-v1")
        XCTAssertNil(older.version)
        XCTAssertEqual(older.accessibilityLabel, "Model, native-v1")
    }

    @MainActor
    func testAutomaticIdentityChangeDiscardsOutstandingPicker() throws {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        var session = FfiSessionState(revision: 1, connectionId: 1, phase: .idle(message: nil),
                                      serverUrl: nil, environmentId: "first", offlineReady: false,
                                      showsOffline: false, hasConnected: true, identityEpoch: 1,
                                      failedTries: 0, startRetries: 0, inGrace: false)
        store.handleState(session)
        let key = ComposerDraftKey.new(project: nil, prompt: "")
        let draft = store.composerDraft(key, initialText: "Private draft")
        let source = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try Data("fixture".utf8).write(to: source)
        defer { try? FileManager.default.removeItem(at: source) }
        let limits = FfiComposerLimits(images: false, maxFileBytes: 1024)
        func pickedFile() throws -> ComposerFile {
            try ComposerFile(copying: source, name: "selected.txt", type: .plainText, limits: limits)
        }
        try draft.append(pickedFile())
        let staged = try XCTUnwrap(draft.files.first?.url)
        let finishPicking = draft.append

        session.revision += 1
        session.connectionId += 1
        session.environmentId = "second"
        session.identityEpoch += 1
        store.handleState(session)

        XCTAssertTrue(draft.text.isEmpty)
        XCTAssertFalse(FileManager.default.fileExists(atPath: staged.path))
        XCTAssertThrowsError(try finishPicking(pickedFile())) { error in
            XCTAssertTrue(error is CancellationError)
        }
        XCTAssertTrue(draft.files.isEmpty)
        let fresh = store.composerDraft(key)
        XCTAssertFalse(fresh === draft)
        XCTAssertFalse(fresh.hasContent)
    }
}
