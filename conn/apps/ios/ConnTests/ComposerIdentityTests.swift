import Synchronization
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

/// In-memory UniFFI boundary. The session never opens a connection or starts an upload.
private final class PickerSession: ConnSession, @unchecked Sendable {
    let client = PickerCore(noHandle: .init())

    override func core() -> ConnCore? { client }
    override func state() -> FfiSessionState {
        FfiSessionState(revision: 1, connectionId: 1, phase: .live(status: .connected),
                        serverUrl: nil, environmentId: "fixture", offlineReady: false, showsOffline: false,
                        hasConnected: true, identityEpoch: 1, failedTries: 0, startRetries: 0, inGrace: false)
    }
    override func openThread(threadId: String) {}
    override func publishedShell(connectionId: UInt64) -> FfiShellSnapshot? { nil }
}

private final class PickerCore: ConnCore, @unchecked Sendable {
    struct Submission: Sendable {
        let target: FfiComposerTarget
        let key: String
        let text: String
        let files: [FfiComposerFile]
        let effectiveModel: String
    }

    let submissions = Mutex<[Submission]>([])
    let projectDefault = "Sonnet"
    let highRemoved = Mutex(false)
    var effort: FfiModelControl {
        let lowOnly = highRemoved.withLock { $0 }
        return FfiModelControl(id: "effort", label: "Effort", values: lowOnly ? ["low"] : ["low", "high"],
                               labels: lowOnly ? ["Low"] : ["Low", "High"], current: "low", toggle: false)
    }

    override func composerLimits() -> FfiComposerLimits { .init(images: true, maxFileBytes: 1024) }
    override func setUploadHandlers(listener: FfiUploadListener, codec: FfiImageCodec) {}
    override func attachUpload(file: FfiComposerFile) {}
    override func dropUpload(id: String) {}

    override func modelPicker(target: FfiModelPickerTarget, query: String, toggled: [String],
                              pendingInstanceId: String?, pendingModel: String?) async -> FfiModelPicker {
        guard case let .draft(project, selection) = target else {
            fatalError("A draft must never read the active thread")
        }
        let label = selection == nil ? (project == nil ? nil : projectDefault) : "Opus"
        var control = effort
        if case let .choice(value) = selection?.options["effort"], control.values.contains(value) {
            control.current = value
        }
        let row = FfiModelPickerRow(instanceId: "claude-work", model: "opus-5-6", label: "Opus", version: "5.6",
                                    updateHint: nil, subtitle: "opus-5-6", controls: [control],
                                    isDefault: false, isLegacy: false, selected: selection != nil)
        let section = FfiModelPickerSection(instanceId: row.instanceId, driver: "claudeAgent", label: "Work",
                                            collapsible: true, collapsed: false, modelCount: 1, models: [row])
        return FfiModelPicker(loaded: true, selectedDriver: label == nil ? nil : section.driver, selectedLabel: label,
                              selectedVersion: selection == nil ? nil : row.version, selectedUpdateHint: nil,
                              editingRow: selection == nil ? nil : row, sections: [section], hasPending: false)
    }

    override func saveDraftModel(projectId: String?, selection: FfiDraftModel?, instanceId: String,
                                 model: String, changes: [String: String]) async throws -> FfiDraftModel? {
        guard instanceId == "claude-work", model == "opus-5-6",
              let value = changes["effort"], effort.values.contains(value) else { return nil }
        return FfiDraftModel(instanceId: instanceId, model: model, options: ["effort": .choice(value: value)])
    }

    override func submitComposer(target: FfiComposerTarget, key: String, text: String,
                                 files: [FfiComposerFile]) async throws -> String {
        guard case let .new(_, selection) = target else { throw FfiError.Closed }
        submissions.withLock {
            $0.append(Submission(target: target, key: key, text: text, files: files,
                                 effectiveModel: selection?.model ?? projectDefault))
        }
        // The resolved project accepts only Low, even if General still offers High.
        if selection?.options["effort"] == .choice(value: "high") {
            throw FfiError.InvalidInput(message: "Model unavailable for this project.")
        }
        return "created"
    }
}

extension ComposerIdentityTests {
    @MainActor
    private func newThread(_ store: CoreStore, project: String?) -> NewThreadDraftView {
        NewThreadDraftView(store: store, initialProjectId: project, initialProjectTitle: project ?? "General") { _ in }
    }

    @MainActor
    func testNewThreadComposerHasChipAndCancelSendsNoOverride() async throws {
        let session = PickerSession(noHandle: .init())
        let store = CoreStore(scope: "test-" + UUID().uuidString, session: session)
        store.openThread("other")
        store.handleThread(FfiThreadSnapshot(
            hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false,
            historyRequestId: nil, historyFailed: false, threadId: "other", projectId: "other-project",
            title: nil, branch: nil, modelLabel: "Unrelated", modelInstanceId: "other-instance",
            activeExecutedModel: "unrelated-release", entries: [], outbox: [], feedDetails: [:],
            delegatedTaskIds: [:], workGroups: [], working: true, activeRunId: "running", queuedCount: 0,
            synchronized: true, pendingApprovals: [], pendingQuestion: nil, activeWorkStartedAtMs: nil,
            serverClockOffsetMs: 0, turnAgents: nil, queueRows: [],
            openState: .init(goal: nil, activity: .working, pendingRequest: nil, unread: false, staleRequestEntryIds: [])
        ), connectionId: 1)
        XCTAssertEqual(store.openThread?.modelLabel, "Unrelated")

        for project in [nil, "p1"] {
            let view = newThread(store, project: project)
            let draft = view.draft
            draft.text = "First turn"
            let key = draft.key
            await draft.refreshModel(in: store)
            // This is the actual trailing slot that used to contain EmptyView.
            let chip: ConnComposerModelChip = view.composer.trailing()
            XCTAssertTrue(chip.enabled)
            XCTAssertEqual(chip.model.title, project == nil ? "Default" : session.client.projectDefault)
            XCTAssertNil(chip.model.runningDetail)
            let sheet = view.modelPickerSheet
            let picker = await store.modelPicker(target: sheet.destination.target)
            var cancelled = ModelPickerDraft()
            cancelled.choose(try XCTUnwrap(picker?.sections.first?.models.first))
            XCTAssertNotNil(cancelled.pending)
            // Cancelling dismisses the sheet without committing its local edits.
            XCTAssertNil(draft.selection)
            XCTAssertEqual(key, draft.key)
            let created = await view.submit(draft)
            XCTAssertEqual(created, "created")
            let submission = try XCTUnwrap(session.client.submissions.withLock { $0.last })
            XCTAssertEqual(submission.target, .new(projectId: project, selection: nil))
            if project != nil { XCTAssertEqual(chip.model.title, submission.effectiveModel) }
        }
    }

    @MainActor
    private func attachFile(to draft: ComposerDraft, in store: CoreStore) throws -> ComposerFile {
        let source = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
        try Data("fixture".utf8).write(to: source)
        defer { try? FileManager.default.removeItem(at: source) }
        try draft.append(ComposerFile(copying: source, name: "test.txt", type: .plainText, limits: store.composerLimits))
        return try XCTUnwrap(draft.files.first)
    }

    @MainActor
    func testResetStaleEffortKeepsDraftAndRetriesWithLaunchDefault() async throws {
        for project in [nil, "p1"] {
            let session = PickerSession(noHandle: .init())
            let store = CoreStore(scope: "test-" + UUID().uuidString, session: session)
            let view = newThread(store, project: project)
            let draft = view.draft
            draft.text = "Keep this message"
            let file = try attachFile(to: draft, in: store)
            let destination = view.modelPickerSheet.destination
            XCTAssertFalse(destination.canReset)
            XCTAssertFalse(ModelPickerDestination.thread("other").canReset)
            let picker = await store.modelPicker(target: destination.target)
            let row = try XCTUnwrap(picker?.sections.first?.models.first)
            var edits = ModelPickerDraft()
            edits.choose(row)
            edits.set(session.client.effort, to: "high", for: row)
            let saved = await destination.save(edits, in: store)
            XCTAssertEqual(saved, .saved)
            let originalKey = draft.key
            session.client.highRemoved.withLock { $0 = true }
            let failed = await view.submit(draft)
            XCTAssertNil(failed)
            XCTAssertEqual(draft.error, "Model unavailable for this project.")

            let reopened = newThread(store, project: project)
            let sheet = reopened.modelPickerSheet
            let current = await store.modelPicker(target: sheet.destination.target)
            let checked = try XCTUnwrap(current?.editingRow)
            XCTAssertTrue(checked.selected)
            XCTAssertEqual(current?.sections.first?.models.count, 1)
            let control = try XCTUnwrap(checked.controls.first)
            XCTAssertEqual(control.values, ["low"])
            XCTAssertEqual(control.current, "low")
            XCTAssertEqual(draft.selection?.options["effort"], .choice(value: "high"))

            var reset = ModelPickerDraft()
            XCTAssertFalse(reset.hasChanges(in: current))
            draft.importing = true
            XCTAssertFalse(sheet.destination.canReset)
            draft.importing = false
            XCTAssertTrue(sheet.destination.canReset)
            reset.useDefault = true
            XCTAssertTrue(reset.hasChanges(in: current))
            XCTAssertTrue(reset.hasChanges(in: nil))
            XCTAssertEqual(draft.key, originalKey, "Staging a reset must leave Cancel safe")
            XCTAssertNotNil(draft.selection)
            let cleared = await sheet.destination.save(reset, in: store)
            XCTAssertEqual(cleared, .saved)
            XCTAssertNil(draft.selection)
            XCTAssertNotEqual(draft.key, originalKey)
            XCTAssertEqual(draft.text, "Keep this message")
            XCTAssertTrue(draft.files.first === file)
            await draft.refreshModel(in: store)
            XCTAssertEqual(reopened.composer.trailing().model.title, project == nil ? "Default" : session.client.projectDefault)
            let retryKey = draft.key
            let created = await reopened.submit(draft)
            XCTAssertEqual(created, "created")
            let attempts = session.client.submissions.withLock { $0 }
            XCTAssertEqual(attempts.count, 2)
            XCTAssertEqual(attempts.first?.key, originalKey)
            let retry = try XCTUnwrap(attempts.last)
            XCTAssertEqual(retry.target, .new(projectId: project, selection: nil))
            XCTAssertEqual(retry.key, retryKey)
            XCTAssertEqual(retry.files.first?.id, file.uploadId)
            XCTAssertEqual(retry.text, "Keep this message")
        }
    }

    @MainActor
    func testDraftChoiceSurvivesReopenFailureAndRetryUntilChanged() async throws {
        let session = PickerSession(noHandle: .init())
        let store = CoreStore(scope: "test-" + UUID().uuidString, session: session)
        let view = newThread(store, project: nil)
        let draft = view.draft
        draft.text = "First turn"
        let file = try attachFile(to: draft, in: store)
        let destination = view.modelPickerSheet.destination
        let picker = await store.modelPicker(target: destination.target)
        let row = try XCTUnwrap(picker?.sections.first?.models.first)
        var edits = ModelPickerDraft()
        edits.choose(row)
        edits.set(session.client.effort, to: "high", for: row)
        let saved = await destination.save(edits, in: store)
        XCTAssertEqual(saved, .saved)
        let choice = FfiDraftModel(instanceId: row.instanceId, model: row.model, options: ["effort": .choice(value: "high")])
        XCTAssertEqual(draft.selection, choice)
        let key = draft.key
        let reopened = newThread(store, project: nil)
        XCTAssertTrue(reopened.draft === draft)
        await reopened.draft.refreshModel(in: store)
        XCTAssertEqual(reopened.composer.trailing().model.accessibilityLabel, "Model, Opus 5.6")
        let current = await store.modelPicker(target: reopened.modelPickerSheet.destination.target)
        let applied = try XCTUnwrap(current?.editingRow)
        XCTAssertEqual(applied.model, "opus-5-6")
        XCTAssertEqual(applied.controls.first?.current, "high")
        var unavailable = ModelPickerDraft()
        unavailable.set(try XCTUnwrap(applied.controls.first), to: "removed", for: applied)
        let rejected = await reopened.modelPickerSheet.destination.save(unavailable, in: store)
        XCTAssertEqual(rejected, .unavailable)
        XCTAssertEqual(draft.selection, choice)
        XCTAssertEqual(draft.key, key)
        XCTAssertTrue(session.client.submissions.withLock { $0.isEmpty })
        for _ in 0..<2 {
            let failed = await reopened.submit(draft)
            XCTAssertNil(failed)
            XCTAssertEqual(draft.error, "Model unavailable for this project.")
            XCTAssertEqual(draft.text, "First turn")
            XCTAssertTrue(draft.files.first === file)
            XCTAssertEqual(draft.selection, choice)
            XCTAssertEqual(draft.key, key)
            XCTAssertFalse(draft.locked)
            let attempt = try XCTUnwrap(session.client.submissions.withLock { $0.last })
            XCTAssertEqual(attempt.target, .new(projectId: nil, selection: choice))
            XCTAssertEqual(attempt.key, key)
            XCTAssertEqual(attempt.files.first?.id, file.uploadId)
            XCTAssertEqual(attempt.text, draft.text)
        }
        var effortOnly = ModelPickerDraft()
        effortOnly.set(try XCTUnwrap(applied.controls.first), to: "low", for: applied)
        let changed = await destination.save(effortOnly, in: store)
        XCTAssertEqual(changed, .saved)
        XCTAssertNotEqual(draft.key, key)
        let changedKey = draft.key
        let result = await reopened.submit(draft)
        XCTAssertEqual(result, "created")
        let final = try XCTUnwrap(session.client.submissions.withLock { $0.last })
        XCTAssertEqual(final.key, changedKey)
        XCTAssertEqual(final.target, .new(projectId: nil, selection: FfiDraftModel(
            instanceId: row.instanceId, model: row.model, options: ["effort": .choice(value: "low")]
        )))
        XCTAssertNil(newThread(store, project: nil).draft.selection)
        XCTAssertNil(newThread(store, project: "other").draft.selection)
    }

    @MainActor
    func testChangingProjectInvalidatesSavedAndInFlightChoice() async throws {
        let session = PickerSession(noHandle: .init())
        let store = CoreStore(scope: "test-" + UUID().uuidString, session: session)
        let view = newThread(store, project: "p1")
        let draft = view.draft
        draft.text = "Keep this"
        let saved = await store.saveDraftModel(draft, instanceId: "claude-work", model: "opus-5-6", changes: ["effort": "high"])
        XCTAssertEqual(saved, .saved)
        let oldTarget = draft.pickerTarget
        let choice = try XCTUnwrap(draft.selection)
        let key = draft.key
        XCTAssertNil(newThread(store, project: "p2").draft.selection)
        draft.selectProject("p2", title: "Other")
        XCTAssertFalse(draft.saveModel(choice, for: oldTarget))
        XCTAssertEqual(draft.launchTarget, .new(projectId: "p2", selection: nil))
        XCTAssertNotEqual(draft.key, key)
        XCTAssertEqual(draft.text, "Keep this")
        draft.importing = true
        XCTAssertFalse(view.composer.trailing().enabled)
    }
}
