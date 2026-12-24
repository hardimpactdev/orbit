import Synchronization
import SwiftUI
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
    /// What this server's General catalog launches by default (`nil` shows "Default").
    let generalDefault = Mutex<String?>(nil)
    /// Upload ids this server was asked to upload, and to drop.
    let attached = Mutex<[String]>([])
    let dropped = Mutex<[String]>([])
    let uploadListener = Mutex<FfiUploadListener?>(nil)
    let highRemoved = Mutex(false)
    var effort: FfiModelControl {
        let lowOnly = highRemoved.withLock { $0 }
        return FfiModelControl(id: "effort", label: "Effort", values: lowOnly ? ["low"] : ["low", "high"],
                               labels: lowOnly ? ["Low"] : ["Low", "High"], current: "low", toggle: false)
    }

    override func composerLimits() -> FfiComposerLimits { .init(images: true, maxFileBytes: 1024) }
    override func setUploadHandlers(listener: FfiUploadListener, codec: FfiImageCodec) {
        uploadListener.withLock { $0 = listener }
    }
    override func attachUpload(file: FfiComposerFile) { attached.withLock { $0.append(file.id) } }
    override func dropUpload(id: String) { dropped.withLock { $0.append(id) } }

    override func modelPicker(target: FfiModelPickerTarget, query: String, toggled: [String],
                              pendingInstanceId: String?, pendingModel: String?) async -> FfiModelPicker {
        guard case let .draft(project, selection) = target else {
            fatalError("A draft must never read the active thread")
        }
        let general = generalDefault.withLock { $0 }
        let label = selection == nil ? (project == nil ? general : projectDefault) : "Opus"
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
        guard case let .new(_, selection) = target else {
            submissions.withLock {
                $0.append(Submission(target: target, key: key, text: text, files: files, effectiveModel: ""))
            }
            return "reply"
        }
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
        NewThreadDraftView(store: store, initialProjectId: project, initialProjectTitle: project ?? "General") { _, _ in }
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
            let chips = view.composer.trailing()
            XCTAssertNil(chips.machineChip, "no machine chip without a fleet")
            let chip = chips.modelChip
            XCTAssertTrue(chip.enabled)
            XCTAssertEqual(chip.model.title, project == nil ? "Default" : session.client.projectDefault)
            XCTAssertNil(chip.model.runningDetail)
            let sheet = try XCTUnwrap(view.modelPickerSheet)
            let picker = await store.modelPicker(target: sheet.destination.target)
            var cancelled = ModelPickerDraft()
            cancelled.choose(try XCTUnwrap(picker?.sections.first?.models.first))
            XCTAssertNotNil(cancelled.pending)
            // Cancelling dismisses the sheet without committing its local edits.
            XCTAssertNil(draft.selection)
            XCTAssertEqual(key, draft.key)
            let created = await view.submit(draft)
            XCTAssertEqual(created?.threadId, "created")
            XCTAssertTrue(created?.owner === store)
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
        return try XCTUnwrap(draft.files.last)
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
            let destination = try XCTUnwrap(view.modelPickerSheet).destination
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
            let sheet = try XCTUnwrap(reopened.modelPickerSheet)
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
            XCTAssertEqual(reopened.composer.trailing().modelChip.model.title, project == nil ? "Default" : session.client.projectDefault)
            let retryKey = draft.key
            let created = await reopened.submit(draft)
            XCTAssertEqual(created?.threadId, "created")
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
        let destination = try XCTUnwrap(view.modelPickerSheet).destination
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
        XCTAssertEqual(reopened.composer.trailing().modelChip.model.accessibilityLabel, "Model, Opus 5.6")
        let reopenedSheet = try XCTUnwrap(reopened.modelPickerSheet)
        let current = await store.modelPicker(target: reopenedSheet.destination.target)
        let applied = try XCTUnwrap(current?.editingRow)
        XCTAssertEqual(applied.model, "opus-5-6")
        XCTAssertEqual(applied.controls.first?.current, "high")
        var unavailable = ModelPickerDraft()
        unavailable.set(try XCTUnwrap(applied.controls.first), to: "removed", for: applied)
        let rejected = await reopenedSheet.destination.save(unavailable, in: store)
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
        XCTAssertEqual(result?.threadId, "created")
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
        XCTAssertFalse(view.composer.trailing().modelChip.enabled)
    }
}

/// One fleet Node's server: a connection that records what reaches it, and the fleet Orbit lists.
private final class MachineSession: ConnSession, @unchecked Sendable {
    let client = PickerCore(noHandle: .init())
    let environment = Mutex("")
    let discovery = Mutex<FfiLinkedDiscovery?>(nil)
    let follows = Mutex<[String]>([])
    /// Holds the fleet lookup open, as a slow Orbit would.
    let hold = Mutex(false)
    /// The disabled links each lookup was asked with, in order.
    let lookups = Mutex<[[String]]>([])
    /// How the lookup fails when no fleet is set: Orbit can't be reached, by default.
    let lookupError = Mutex(FfiError.Orbit(message: "Orbit is off", reason: .unreachable))

    static func make(_ environment: String, discovery: FfiLinkedDiscovery? = nil) -> MachineSession {
        let session = MachineSession(noHandle: .init())
        session.environment.withLock { $0 = environment }
        session.discovery.withLock { $0 = discovery }
        return session
    }

    override func core() -> ConnCore? { client }
    override func state() -> FfiSessionState {
        .machine(environment.withLock { $0 }, revision: 1, phase: .live(status: .connected))
    }
    override func openThread(threadId: String) {}
    override func closeThread(threadId: String) {}
    override func signOut() {}
    override func suspend() {}
    override func publishedShell(connectionId: UInt64) -> FfiShellSnapshot? { nil }
    override func activeRemoteChildEnvironments() async -> [String] { [] }
    override func followEnvironment(environmentId: String, saved: FfiSavedSession?) {
        follows.withLock { $0.append(environmentId) }
    }
    override func linkedNodes(primaryId: String, savedSessions: [FfiSavedSession], disabled: [String],
                              demand: [String], instanceOptIn: [String]) async throws -> FfiLinkedDiscovery {
        lookups.withLock { $0.append(disabled) }
        while hold.withLock({ $0 }) { try await Task.sleep(for: .milliseconds(5)) }
        guard let discovery = discovery.withLock({ $0 }) else { throw lookupError.withLock { $0 } }
        return discovery
    }
}

private extension FfiSessionState {
    static func machine(_ environment: String, revision: UInt64, phase: FfiSessionPhase) -> FfiSessionState {
        FfiSessionState(revision: revision, connectionId: 1, phase: phase, serverUrl: nil, environmentId: environment,
                        offlineReady: false, showsOffline: false, hasConnected: true, identityEpoch: 1,
                        failedTries: 0, startRetries: 0, inGrace: false)
    }
}

private func fleetNode(_ id: String, _ title: String, usable: Bool = true) -> FfiNodeChoice {
    FfiNodeChoice(node: FfiOrbitEnvironment(
        serverId: id, label: title, displayTitle: title, displaySubtitle: "", nodeName: title,
        url: "http://\(title).test:3773", roles: [], hasAgentRole: false, status: .registered, isLocal: false,
        isNode: true, isAwake: true, instanceId: nil, instanceName: nil, projectId: nil, projectName: nil,
        projectSlug: nil, instanceUrl: nil, powerState: nil, serverVersion: nil, registeredBy: nil
    ), usable: usable)
}

private func fleetDiscovery(_ nodes: [FfiNodeChoice], agent: String?, inventoryComplete: Bool = true,
                            unresolved: [String] = [], targets: [FfiOrbitEnvironment] = []) -> FfiLinkedDiscovery {
    FfiLinkedDiscovery(orbitNodeName: "phone", primaryLabel: nil, targets: targets, unresolvedEndpoints: [],
                       unresolvedServerIds: unresolved, goneServerIds: [], nodes: nodes, primaryAgentId: agent,
                       inventoryComplete: inventoryComplete)
}

/// The main store on `home`, the fleet's `agent` and a spare connected machine, and a failed one,
/// each linked the way discovery links them. Restores the app's saved links afterwards.
@MainActor
private struct Fleet {
    let root: CoreStore
    let home: MachineSession
    let agent: CoreStore
    let agentSession: MachineSession
    let spare: CoreStore
    let spareSession: MachineSession

    init(test: XCTestCase, agentId: String? = "env-agent", linkAgent: Bool = true) {
        let defaults = UserDefaults.standard
        let savedLinks = defaults.stringArray(forKey: "linkedSessions")
        let savedDisabled = defaults.stringArray(forKey: "disabledOrbitLinks")
        test.addTeardownBlock {
            defaults.set(savedLinks, forKey: "linkedSessions")
            defaults.set(savedDisabled, forKey: "disabledOrbitLinks")
        }
        // An agent whose link is turned off in Settings has no store here.
        defaults.set(linkAgent ? ["env-off"] : ["env-off", "env-agent"], forKey: "disabledOrbitLinks")
        home = .make("env-home", discovery: fleetDiscovery([
            fleetNode("env-agent", "agent"), fleetNode("env-down", "down"), fleetNode("env-home", "home"),
            fleetNode("env-new", "new"), fleetNode("env-off", "off"), fleetNode("env-gone", "gone", usable: false),
            fleetNode("env-spare", "spare"),
        ], agent: agentId))
        root = CoreStore(scope: "", session: home)
        agentSession = .make("env-agent")
        agentSession.client.generalDefault.withLock { $0 = "Nova" }
        agent = CoreStore(scope: "agent-scope-" + UUID().uuidString, session: agentSession)
        spareSession = .make("env-spare")
        spareSession.client.generalDefault.withLock { $0 = "Spark" }
        spare = CoreStore(scope: "spare-scope-" + UUID().uuidString, session: spareSession)
        let down = CoreStore(scope: "down-scope-" + UUID().uuidString, session: MachineSession.make("env-down"))
        down.handleState(.machine("env-down", revision: 2, phase: .failed(message: "Refused", detail: nil, retry: .primaryAgent)))
        for child in linkAgent ? [agent, spare, down] : [spare, down] { root.registerLinked(child) }
    }

    func setAgent(_ phase: FfiSessionPhase, revision: UInt64) {
        agent.handleState(.machine("env-agent", revision: revision, phase: phase))
    }
}

extension ComposerIdentityTests {
    @MainActor
    private func waitUntil(_ condition: () -> Bool) async {
        for _ in 0..<200 where !condition() { try? await Task.sleep(for: .milliseconds(5)) }
    }

    @MainActor
    private func draftView(_ store: CoreStore, project: String? = nil, fleet: CoreStore? = nil) -> NewThreadDraftView {
        NewThreadDraftView(store: store, initialProjectId: project, initialProjectTitle: project ?? "General",
                           fleet: fleet) { _, _ in }
    }

    /// The view's `.task`: bind the draft to its machine, then read that machine's first model.
    @MainActor
    private func settle(_ view: NewThreadDraftView) async {
        view.fleet.bindDraft(view.draft, home: view.store)
        if let destination = view.destination { await view.draft.refreshModel(in: destination) }
    }

    @MainActor
    func testMachineChipStartsOnTheAgentMovesTheDraftAndLaunchesInTheChosenStore() async throws {
        let fleet = Fleet(test: self)
        let view = draftView(fleet.root)
        let draft = view.draft
        await settle(view)
        XCTAssertNil(view.composer.trailing().machineChip, "no chip before Orbit lists the fleet")
        XCTAssertEqual(draft.resolution, .unresolved)
        XCTAssertNil(draft.uploads)
        XCTAssertNil(view.destination)
        XCTAssertFalse(view.composer.limits.images, "no add button before the fleet answers")
        XCTAssertFalse(view.composer.trailing().modelChip.enabled)

        // Text and a file before the fleet answers resolve nothing and upload nothing.
        draft.text = "Keep this message"
        let pending = try attachFile(to: draft, in: fleet.root)
        XCTAssertEqual(draft.resolution, .unresolved)
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.attached.withLock { $0.isEmpty })
        }

        // The answer puts the draft on the primary agent, in its catalog, with a fresh copy.
        await fleet.root.discoverLinked()
        XCTAssertEqual(fleet.root.machineNodes.map(\.node.serverId),
                       ["env-agent", "env-down", "env-home", "env-new", "env-off", "env-gone", "env-spare"])
        XCTAssertEqual(view.composer.trailing().machineChip?.title, "agent")
        await settle(view)
        var chips = view.composer.trailing()
        XCTAssertEqual(chips.machineChip?.title, "agent")
        XCTAssertEqual(chips.machineChip?.available, true)
        XCTAssertEqual(chips.modelChip.model.title, "Nova")
        XCTAssertEqual(draft.resolution, .machine(id: "env-agent", label: "agent"))
        XCTAssertTrue(view.destination === fleet.agent)
        XCTAssertTrue(draft.uploads === fleet.agent.uploads)
        XCTAssertFalse(draft.files.first === pending)
        let onAgentId = try XCTUnwrap(draft.files.first?.uploadId)
        XCTAssertNotEqual(onAgentId, pending.uploadId, "the file is copied again for the agent")
        XCTAssertEqual(draft.text, "Keep this message")
        // A second file still uploading, the first ready.
        let secondId = try attachFile(to: draft, in: fleet.agent).uploadId
        let readyId = onAgentId
        fleet.agentSession.client.uploadListener.withLock { $0 }?.onUpload(id: readyId, status: .ready)
        await waitUntil { fleet.agent.uploads.statuses[readyId] == .ready }
        XCTAssertEqual(fleet.agent.uploads.statuses[readyId], .ready)
        XCTAssertNil(fleet.agent.uploads.statuses[secondId])
        XCTAssertEqual(fleet.agentSession.client.attached.withLock { $0 }, [onAgentId, secondId])
        XCTAssertTrue(fleet.home.client.attached.withLock { $0.isEmpty })

        // Every Node is listed; offline, failed, turned off and removed ones can't be picked.
        let rows = Dictionary(uniqueKeysWithValues: view.machinePickerSheet.store.machineNodes.map {
            ($0.node.serverId, fleet.root.machineAvailability($0))
        })
        XCTAssertEqual(rows, ["env-agent": .ready, "env-down": .failed, "env-home": .ready, "env-new": .notConnected,
                              "env-off": .turnedOff, "env-gone": .unusable, "env-spare": .ready])
        XCTAssertEqual(rows.filter { $0.value.selectable }.keys.sorted(), ["env-agent", "env-home", "env-new", "env-spare"])
        XCTAssertEqual(view.machinePickerSheet.selected, "env-agent")
        fleet.root.selectMachine("env-down", for: draft)
        fleet.root.selectMachine("env-off", for: draft)
        XCTAssertEqual(draft.machine, "env-agent", "only a pick of an available machine changes it")
        XCTAssertTrue(draft.uploads === fleet.agent.uploads)

        // A model saved on the agent; then the draft moves to the spare machine.
        let sheet = try XCTUnwrap(view.modelPickerSheet)
        XCTAssertTrue(sheet.store === fleet.agent)
        let saved = await fleet.agent.saveDraftModel(draft, instanceId: "claude-work", model: "opus-5-6",
                                                     changes: ["effort": "high"])
        XCTAssertEqual(saved, .saved)
        let agentChoice = try XCTUnwrap(draft.selection)
        let staleBinding = draft.binding
        view.machinePickerSheet.onSelect("env-spare")
        XCTAssertEqual(draft.machine, "env-spare")
        XCTAssertNil(draft.selection, "the agent's options don't follow the draft")
        XCTAssertFalse(draft.saveModel(agentChoice, for: draft.pickerTarget, binding: staleBinding),
                       "a save that started on the agent is ignored")
        await settle(view)
        chips = view.composer.trailing()
        XCTAssertEqual(chips.machineChip?.title, "spare")
        XCTAssertEqual(chips.modelChip.model.title, "Spark")
        let onSpare = draft.files.map(\.uploadId)
        XCTAssertEqual(onSpare.count, 2, "the ready and the pending file both move")
        XCTAssertEqual(fleet.spareSession.client.attached.withLock { $0 }, onSpare)
        XCTAssertTrue(Set(onSpare).isDisjoint(with: [pending.uploadId, onAgentId, secondId]),
                      "no upload id of another server is reused")
        await waitUntil { Set(fleet.agentSession.client.dropped.withLock { $0 }).isSuperset(of: [onAgentId, secondId]) }
        XCTAssertTrue(Set(fleet.agentSession.client.dropped.withLock { $0 }).isSuperset(of: [onAgentId, secondId]),
                      "the agent's copies are dropped once the draft leaves it")

        // The pick survives reopening; the launch goes to the spare's server alone.
        let reopened = draftView(fleet.root)
        XCTAssertTrue(reopened.draft === draft)
        XCTAssertEqual(reopened.composer.trailing().machineChip?.title, "spare")
        let key = draft.key
        let launchedResult = await reopened.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.spare)
        XCTAssertTrue(fleet.root.owner(forScope: launched.owner.scope) === fleet.spare,
                      "the new thread's route opens in the spare machine's store")
        let sent = try XCTUnwrap(fleet.spareSession.client.submissions.withLock { $0 }.first)
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.count }, 1)
        XCTAssertEqual(sent.target, .new(projectId: nil, selection: nil))
        XCTAssertEqual(sent.key, key)
        XCTAssertEqual(sent.text, "Keep this message")
        XCTAssertEqual(sent.files.map(\.id), onSpare)
        for elsewhere in [fleet.home, fleet.agentSession] {
            XCTAssertTrue(elsewhere.client.submissions.withLock { $0.isEmpty }, "never launched elsewhere")
        }

        // A follow-up goes to the machine that owns the thread.
        let reply = fleet.spare.composerDraft(.thread(launched.threadId))
        reply.text = "And then?"
        let replied = await fleet.spare.submit(reply, for: .thread(launched.threadId),
                                               to: .reply(threadId: launched.threadId, mode: .queue))
        XCTAssertEqual(replied, "reply")
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.count }, 2)

        // The next draft is fresh and starts on the agent again.
        let fresh = draftView(fleet.root)
        XCTAssertFalse(fresh.draft === draft)
        XCTAssertNil(fresh.draft.machine)
        XCTAssertEqual(fresh.composer.trailing().machineChip?.title, "agent")
    }

    @MainActor
    func testDisconnectedOrDroppedMachineKeepsTheDraftAndLaunchesNowhere() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let view = draftView(fleet.root)
        let draft = view.draft
        draft.text = "Wait for the agent"
        await settle(view)
        let file = try attachFile(to: draft, in: fleet.agent)
        XCTAssertEqual(fleet.agentSession.client.attached.withLock { $0 }, [file.uploadId])

        // The default agent drops: Send names it, keeps everything and launches nowhere.
        fleet.setAgent(.live(status: .reconnecting(attempt: 1)), revision: 2)
        let chip = try XCTUnwrap(view.composer.trailing().machineChip)
        XCTAssertFalse(chip.available)
        XCTAssertTrue(view.composer.canSend, "Send stays available to say why it can't go")
        let key = draft.key
        let refused = await view.submit(draft)
        XCTAssertNil(refused)
        XCTAssertEqual(draft.error, "agent is not connected. Your message is kept; send it again once agent is back.")
        XCTAssertEqual(draft.text, "Wait for the agent")
        XCTAssertTrue(draft.files.first === file)
        XCTAssertEqual(draft.key, key)
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.submissions.withLock { $0.isEmpty })
        }

        // Back again: the same draft sends to the agent once.
        fleet.setAgent(.live(status: .connected), revision: 3)
        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.agent)
        let sent = try XCTUnwrap(fleet.agentSession.client.submissions.withLock { $0 }.first)
        XCTAssertEqual(sent.key, key)
        XCTAssertEqual(sent.files.map(\.id), [file.uploadId])
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })

        // A picked machine that disappears refuses the same way, with the pick kept.
        let next = draftView(fleet.root)
        next.draft.text = "For spare"
        fleet.root.selectMachine("env-spare", for: next.draft)
        fleet.root.removeLinked(fleet.spare.scope)
        let gone = await next.submit(next.draft)
        XCTAssertNil(gone)
        XCTAssertEqual(next.draft.machine, "env-spare")
        XCTAssertEqual(next.draft.text, "For spare")
        XCTAssertEqual(next.draft.error, "spare is not connected. Your message is kept; send it again once spare is back.")
        XCTAssertTrue(fleet.spareSession.client.submissions.withLock { $0.isEmpty })
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.count }, 0)
        XCTAssertEqual(fleet.agentSession.client.submissions.withLock { $0.count }, 1)
    }

    @MainActor
    func testProjectDraftsStayPutUntilPickedAndNoAgentMeansNoChip() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let project = draftView(fleet.root, project: "p1")
        let draft = project.draft
        draft.text = "Project work"
        await settle(project)
        XCTAssertNil(fleet.root.draftMachine(draft), "an unpicked project draft is unchanged")
        XCTAssertTrue(project.destination === fleet.root)
        XCTAssertEqual(project.composer.trailing().machineChip?.title, "home")
        XCTAssertEqual(project.composer.trailing().modelChip.model.title, fleet.home.client.projectDefault)
        fleet.root.selectMachine("env-home", for: draft)
        XCTAssertNil(draft.projectId, "a pick makes the draft General there")
        XCTAssertEqual(draft.launchTarget, .new(projectId: nil, selection: nil))
        let launchedResult = await project.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.root)
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.first?.target }, .new(projectId: nil, selection: nil))

        // No primary agent, or Orbit unreachable: no chip, today's primary connection.
        for orbitOff in [false, true] {
            let alone = Fleet(test: self, agentId: nil)
            if orbitOff { alone.home.discovery.withLock { $0 = nil } }
            await alone.root.discoverLinked()
            XCTAssertFalse(alone.root.offersMachines)
            let general = draftView(alone.root)
            general.draft.text = "Here"
            await settle(general)
            XCTAssertNil(general.composer.trailing().machineChip)
            XCTAssertTrue(general.destination === alone.root)
            XCTAssertEqual(general.draft.resolution, .home)
            let hereResult = await general.submit(general.draft)
            let here = try XCTUnwrap(hereResult)
            XCTAssertTrue(here.owner === alone.root)
            XCTAssertTrue(alone.agentSession.client.submissions.withLock { $0.isEmpty })
        }
    }

    @MainActor
    func testFleetChangesNeverMoveAnUnsentDraft() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let general = draftView(fleet.root)
        general.draft.text = "On the agent"
        await settle(general)
        XCTAssertEqual(general.draft.machine, "env-agent")
        let picked = draftView(fleet.root, project: "p1")
        picked.draft.text = "On spare"
        picked.machinePickerSheet.onSelect("env-spare")
        await settle(picked)
        let file = try attachFile(to: picked.draft, in: fleet.spare)
        let nodes = fleet.root.machineNodes

        // The agent role moves to spare: the started draft stays on the agent.
        fleet.home.discovery.withLock { $0 = fleetDiscovery(nodes, agent: "env-spare") }
        await fleet.root.discoverLinked()
        XCTAssertEqual(fleet.root.primaryAgentId, "env-spare")
        await settle(general)
        XCTAssertEqual(general.draft.machine, "env-agent")
        XCTAssertTrue(general.destination === fleet.agent)
        XCTAssertEqual(general.composer.trailing().machineChip?.title, "agent")

        // No agent at all: no chip for a new draft, but both drafts keep their machines.
        fleet.home.discovery.withLock { $0 = fleetDiscovery(nodes, agent: nil) }
        await fleet.root.discoverLinked()
        XCTAssertFalse(fleet.root.offersMachines)
        XCTAssertNil(draftView(fleet.root, project: "p2").composer.trailing().machineChip)
        await settle(picked)
        XCTAssertEqual(picked.composer.trailing().machineChip?.title, "spare")
        XCTAssertTrue(picked.draft.uploads === fleet.spare.uploads)
        XCTAssertTrue(picked.draft.files.first === file)
        XCTAssertTrue(fleet.home.client.attached.withLock { $0.isEmpty }, "nothing rebinds to the main store")
        let launchedResult = await picked.submit(picked.draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.spare)
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.map(\.files.first?.id) }, [file.uploadId])

        // The agent leaves the fleet: the draft is refused by name and launches nowhere.
        fleet.home.discovery.withLock { $0 = fleetDiscovery(nodes.filter { $0.node.serverId != "env-agent" }, agent: nil) }
        await fleet.root.discoverLinked()
        await settle(general)
        let refused = await general.submit(general.draft)
        XCTAssertNil(refused)
        XCTAssertEqual(general.draft.error,
                       "agent is no longer available in this fleet. Your message is kept; choose another machine.")
        XCTAssertEqual(general.draft.text, "On the agent")
        XCTAssertEqual(general.draft.machine, "env-agent")
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })
        XCTAssertTrue(fleet.agentSession.client.submissions.withLock { $0.isEmpty })
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.count }, 1)
    }

    @MainActor
    func testUnavailableDefaultAgentKeepsFilesOnTheDevice() async throws {
        let fleet = Fleet(test: self, linkAgent: false)
        await fleet.root.discoverLinked()
        let view = draftView(fleet.root)
        let draft = view.draft
        draft.text = "Agent is off"
        await settle(view)
        XCTAssertEqual(draft.machine, "env-agent")
        XCTAssertNil(view.destination)
        XCTAssertNil(draft.uploads)
        XCTAssertFalse(view.canAttach)
        XCTAssertFalse(view.composer.limits.images, "no add button while the agent has no store here")
        XCTAssertNil(view.composer.limits.maxFileBytes)
        XCTAssertEqual(view.composer.trailing().machineChip?.title, "agent")
        XCTAssertEqual(view.composer.trailing().machineChip?.available, false)
        // A Photos pick still in flight lands in the draft but uploads nowhere.
        let file = try attachFile(to: draft, in: fleet.root)
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.attached.withLock { $0.isEmpty })
        }
        let refused = await view.submit(draft)
        XCTAssertNil(refused)
        XCTAssertEqual(draft.error, "agent is not connected. Your message is kept; send it again once agent is back.")
        XCTAssertTrue(draft.files.first === file)
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })

        // Picking the main machine uploads a fresh copy there only then, and launches there.
        view.machinePickerSheet.onSelect("env-home")
        let copy = try XCTUnwrap(draft.files.first)
        XCTAssertEqual(fleet.home.client.attached.withLock { $0 }, [copy.uploadId])
        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.root)
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.first?.files.map(\.id) }, [copy.uploadId])
    }

    @MainActor
    func testLinkedTemplateOffersTheFleetAndLaunchesGeneralOnThePick() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let template = draftView(fleet.spare, project: "p1", fleet: fleet.root)
        let draft = template.draft
        draft.text = "From a template"
        await settle(template)
        XCTAssertNil(fleet.root.draftMachine(draft), "an unpicked project stays on its own machine")
        XCTAssertTrue(template.destination === fleet.spare)
        XCTAssertTrue(draft.uploads === fleet.spare.uploads)
        XCTAssertEqual(template.composer.trailing().machineChip?.title, "spare")
        XCTAssertEqual(template.composer.trailing().modelChip.model.title, fleet.spareSession.client.projectDefault)

        template.machinePickerSheet.onSelect("env-agent")
        XCTAssertNil(draft.projectId)
        await settle(template)
        XCTAssertTrue(template.destination === fleet.agent)
        XCTAssertEqual(template.composer.trailing().modelChip.model.title, "Nova")
        let launchedResult = await template.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.agent)
        XCTAssertTrue(fleet.root.owner(forScope: launched.owner.scope) === fleet.agent,
                      "the new thread opens in the agent's store, not the template's")
        XCTAssertEqual(fleet.agentSession.client.submissions.withLock { $0.map(\.target) },
                       [.new(projectId: nil, selection: nil)])
        XCTAssertTrue(fleet.spareSession.client.submissions.withLock { $0.isEmpty })
        XCTAssertFalse(draftView(fleet.spare, project: "p1", fleet: fleet.root).draft === draft)

        // A template that already has text, switched to General in the project sheet: it is
        // unresolved again and starts on the primary agent, never on spare.
        let other = NewThreadDraftView(store: fleet.spare, initialProjectId: "p2", initialProjectTitle: "p2",
                                       initialPrompt: "Template prompt", fleet: fleet.root) { _, _ in }
        XCTAssertEqual(other.draft.text, "Template prompt")
        other.draft.selectProject(nil, title: "General")
        XCTAssertEqual(other.draft.resolution, .unresolved)
        XCTAssertNil(other.destination)
        XCTAssertFalse(other.canAttach)
        await settle(other)
        XCTAssertEqual(other.draft.resolution, .machine(id: "env-agent", label: "agent"))
        XCTAssertTrue(other.destination === fleet.agent)
        XCTAssertEqual(other.composer.trailing().machineChip?.title, "agent")
        let file = try attachFile(to: other.draft, in: fleet.agent)
        let otherResult = await other.submit(other.draft)
        let otherLaunch = try XCTUnwrap(otherResult)
        XCTAssertTrue(otherLaunch.owner === fleet.agent)
        let sent = try XCTUnwrap(fleet.agentSession.client.submissions.withLock { $0.last })
        XCTAssertEqual(sent.text, "Template prompt")
        XCTAssertEqual(sent.target, .new(projectId: nil, selection: nil))
        XCTAssertEqual(sent.files.map(\.id), [file.uploadId])
        XCTAssertTrue(fleet.spareSession.client.attached.withLock { $0.isEmpty }, "nothing uploads to spare")
        XCTAssertTrue(fleet.spareSession.client.submissions.withLock { $0.isEmpty }, "nothing launches on spare")
    }

    @MainActor
    func testAgentNamedLaterNeverMovesADraftResolvedHome() async throws {
        let fleet = Fleet(test: self, agentId: nil)
        await fleet.root.discoverLinked()
        XCTAssertFalse(fleet.root.offersMachines)
        let view = draftView(fleet.root)
        let draft = view.draft
        await settle(view)
        XCTAssertEqual(draft.resolution, .home, "the fleet answered without a primary agent")
        XCTAssertNil(view.composer.trailing().machineChip)
        draft.text = "Started on home"
        let saved = await fleet.root.saveDraftModel(draft, instanceId: "claude-work", model: "opus-5-6",
                                                    changes: ["effort": "low"])
        XCTAssertEqual(saved, .saved)
        let choice = try XCTUnwrap(draft.selection)
        let file = try attachFile(to: draft, in: fleet.root)
        let key = draft.key

        // A routine discovery now names spare as the primary agent.
        let nodes = fleet.root.machineNodes
        fleet.home.discovery.withLock { $0 = fleetDiscovery(nodes, agent: "env-spare") }
        await fleet.root.discoverLinked()
        XCTAssertEqual(fleet.root.primaryAgentId, "env-spare")
        for opened in [view, draftView(fleet.root)] {
            XCTAssertTrue(opened.draft === draft)
            await settle(opened)
            XCTAssertEqual(draft.resolution, .home, "a later answer never moves a resolved draft")
            XCTAssertTrue(opened.destination === fleet.root)
            XCTAssertEqual(opened.composer.trailing().machineChip?.title, "home")
        }
        XCTAssertTrue(draft.uploads === fleet.root.uploads)
        XCTAssertTrue(draft.files.first === file)
        XCTAssertEqual(draft.selection, choice)
        XCTAssertEqual(draft.key, key)
        XCTAssertTrue(fleet.spareSession.client.attached.withLock { $0.isEmpty }, "no file goes to spare")

        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.root)
        let sent = try XCTUnwrap(fleet.home.client.submissions.withLock { $0.first })
        XCTAssertEqual(sent.target, .new(projectId: nil, selection: choice))
        XCTAssertEqual(sent.files.map(\.id), [file.uploadId])
        XCTAssertTrue(fleet.spareSession.client.submissions.withLock { $0.isEmpty })

        // The next fresh draft starts on the new agent.
        let fresh = draftView(fleet.root)
        XCTAssertFalse(fresh.draft === draft)
        XCTAssertEqual(fresh.composer.trailing().machineChip?.title, "spare")
        await settle(fresh)
        XCTAssertEqual(fresh.draft.machine, "env-spare")
        XCTAssertTrue(fresh.destination === fleet.spare)
    }

    @MainActor
    func testSendBeforeTheFirstFleetAnswerWaitsForItAndLaunchesOnTheAgent() async throws {
        let fleet = Fleet(test: self)
        let view = draftView(fleet.root)
        let draft = view.draft
        await settle(view)
        draft.text = "Typed while Orbit is slow"
        let file = try attachFile(to: draft, in: fleet.root)
        XCTAssertTrue(view.composer.canSend, "Send waits for the fleet instead of being hidden")

        fleet.home.hold.withLock { $0 = true }
        let lookup = Task { await fleet.root.discoverLinked() }
        await waitUntil { fleet.root.discovering }
        XCTAssertTrue(fleet.root.discovering)
        let send = Task { await view.submit(draft) }
        await waitUntil { draft.sending }
        XCTAssertTrue(draft.locked, "the draft waits for the lookup under way")
        XCTAssertFalse(view.composer.editable, "the text is locked while Send waits")
        XCTAssertThrowsError(try attachFile(to: draft, in: fleet.root), "no file joins a message being sent")
        XCTAssertEqual(draft.files.count, 1)
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.attached.withLock { $0.isEmpty })
            XCTAssertTrue(session.client.submissions.withLock { $0.isEmpty })
        }
        fleet.home.hold.withLock { $0 = false }
        let launchedResult = await send.value
        await lookup.value
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.agent)
        let sent = try XCTUnwrap(fleet.agentSession.client.submissions.withLock { $0.first })
        XCTAssertEqual(fleet.agentSession.client.submissions.withLock { $0.count }, 1)
        XCTAssertEqual(sent.text, "Typed while Orbit is slow")
        XCTAssertEqual(sent.target, .new(projectId: nil, selection: nil))
        let copyIds = sent.files.map(\.id)
        XCTAssertEqual(copyIds.count, 1)
        XCTAssertNotEqual(copyIds.first, file.uploadId)
        XCTAssertEqual(fleet.agentSession.client.attached.withLock { $0 }, copyIds)
        XCTAssertTrue(fleet.home.client.attached.withLock { $0.isEmpty }, "nothing uploads to the main store")
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty }, "nothing launches on the main store")
    }

    @MainActor
    func testFailedFleetLookupKeepsTheDraftAndNeverFallsBackHome() async throws {
        let fleet = Fleet(test: self)
        fleet.home.discovery.withLock { $0 = nil }
        // Orbit answered, but refused: not an outage, so no fallback to home.
        fleet.home.lookupError.withLock { $0 = .Orbit(message: "Orbit refused this device", reason: .accessRequired) }
        let view = draftView(fleet.root)
        let draft = view.draft
        draft.text = "Not without the fleet"
        let file = try attachFile(to: draft, in: fleet.root)
        let refused = await view.submit(draft)
        XCTAssertNil(refused)
        XCTAssertEqual(draft.error,
                       "Could not find this fleet's machines: Orbit refused this device. Your message is kept; send it again.")
        XCTAssertEqual(draft.resolution, .unresolved)
        XCTAssertTrue(view.composer.editable, "a failed send unlocks the draft with its content")
        XCTAssertEqual(draft.text, "Not without the fleet")
        XCTAssertTrue(draft.files.first === file)
        XCTAssertFalse(draft.locked)
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.attached.withLock { $0.isEmpty })
            XCTAssertTrue(session.client.submissions.withLock { $0.isEmpty })
        }

        // Orbit answers without a primary agent: the same draft resolves home and launches there.
        fleet.home.discovery.withLock { $0 = fleetDiscovery([fleetNode("env-home", "home")], agent: nil) }
        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.root)
        XCTAssertEqual(draft.resolution, .home)
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.count }, 1)
        XCTAssertTrue(fleet.agentSession.client.submissions.withLock { $0.isEmpty })
    }

    @MainActor
    func testOrbitOutageSendsANeverResolvedDraftHomeButNeverMovesAResolvedMachine() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let onAgent = draftView(fleet.root)
        onAgent.draft.text = "For the agent"
        await settle(onAgent)
        XCTAssertEqual(onAgent.draft.machine, "env-agent")
        let picked = draftView(fleet.root, project: "p1")
        picked.draft.text = "For spare"
        picked.machinePickerSheet.onSelect("env-spare")

        // Orbit can't be reached; the agent and spare drop, the main connection stays up.
        fleet.home.discovery.withLock { $0 = nil }
        await fleet.root.discoverLinked()
        XCTAssertTrue(fleet.root.orbitOff)
        XCTAssertFalse(fleet.root.offersMachines)
        fleet.setAgent(.live(status: .reconnecting(attempt: 1)), revision: 2)
        fleet.spare.handleState(.machine("env-spare", revision: 2, phase: .live(status: .reconnecting(attempt: 1))))

        // A fresh draft resolves home and launches on the live primary, without a picker.
        let fresh = draftView(fleet.root, project: "p2")
        fresh.draft.selectProject(nil, title: "General")
        fresh.draft.text = "During the outage"
        await settle(fresh)
        XCTAssertEqual(fresh.draft.resolution, .home)
        XCTAssertNil(fresh.composer.trailing().machineChip)
        let file = try attachFile(to: fresh.draft, in: fleet.root)
        let freshResult = await fresh.submit(fresh.draft)
        let launched = try XCTUnwrap(freshResult)
        XCTAssertTrue(launched.owner === fleet.root)
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.map(\.files.first?.id) }, [file.uploadId])

        // Drafts already on a machine never fall back to the primary.
        for (view, name) in [(onAgent, "agent"), (picked, "spare")] {
            let refusedResult = await view.submit(view.draft)
            XCTAssertNil(refusedResult)
            XCTAssertEqual(view.draft.error,
                           "\(name) is not connected. Your message is kept; send it again once \(name) is back.")
            XCTAssertNotNil(view.draft.machine)
        }
        XCTAssertEqual(fleet.home.client.submissions.withLock { $0.count }, 1)
        XCTAssertTrue(fleet.agentSession.client.submissions.withLock { $0.isEmpty })
        XCTAssertTrue(fleet.spareSession.client.submissions.withLock { $0.isEmpty })
    }

    /// A 390 pt iPhone in portrait: the composer row is 358 pt after the screen and pill insets.
    /// Long machine and model labels truncate so the text keeps its room beside the attachment
    /// button, the chips, the microphone and Send.
    @MainActor
    func testCompactWidthKeepsTheFieldWithLongLabelsAndAttachments() {
        let row: CGFloat = 390 - 2 * ComposerSheet.screenInset - 2 * 4
        XCTAssertEqual(row, 358)
        let attach = ComposerRowLayout.control
        let controls = HStack(spacing: 0) {
            NewThreadChips(
                machineChip: ConnComposerMachineChip(title: "build-server-with-a-long-name", available: true) {},
                modelChip: ConnComposerModelChip(model: ComposerModel(
                    picker: nil, fallback: "A model with a very long display name", executedModel: nil)) {}
            )
            Color.clear.frame(width: 44, height: 44) // microphone
            Color.clear.frame(width: 44, height: 44) // Send
        }
        let host = UIHostingController(rootView: controls)
        let ideal = host.sizeThatFits(in: CGSize(width: CGFloat.greatestFiniteMagnitude, height: 44)).width
        XCTAssertGreaterThan(ideal, row - attach, "at full length the controls alone overflow the row")

        let room = ComposerRowLayout.trailingRoom(ideal: ideal, row: row, leading: attach, expanded: false)
        XCTAssertEqual(room, row - attach - ComposerRowLayout.minField)
        let fitted = host.sizeThatFits(in: CGSize(width: room, height: 44)).width
        XCTAssertLessThanOrEqual(fitted, room, "the chips truncate into the room offered")
        XCTAssertGreaterThanOrEqual(row - attach - fitted, ComposerRowLayout.minField, "the field keeps its width")
        XCTAssertEqual(ComposerRowLayout.trailingRoom(ideal: ideal, row: row, leading: attach, expanded: true), row - attach)

        // A measured row with no room left wraps the text above the controls; unmeasured does not.
        XCTAssertTrue(ComposerInputMetrics.expands("Ask anything", rowWidth: row, room: 0))
        XCTAssertTrue(ComposerInputMetrics.expands("Ask anything", rowWidth: row, room: -40))
        XCTAssertFalse(ComposerInputMetrics.expands("Ask anything", rowWidth: 0, room: -40))
        let field = row - attach - fitted - ComposerInputMetrics.leadingInset(expanded: false, hasLeadingControl: true)
        XCTAssertFalse(ComposerInputMetrics.expands("Ask anything", rowWidth: row, room: field))
        XCTAssertTrue(ComposerInputMetrics.expands("Please look at the failing deploy check and fix it",
                                                   rowWidth: row, room: field))
    }

    /// The Node registry answers while the Instance or Project registry fails (a 503 or a
    /// timeout, `linkedNodes` then reports an incomplete inventory): a fresh draft still starts on
    /// the primary agent with its model and attachments, and launches once there.
    @MainActor
    func testNodeAnswerWithASiblingOutageStillLaunchesOnTheAgent() async throws {
        let fleet = Fleet(test: self)
        let nodes = [fleetNode("env-agent", "agent"), fleetNode("env-home", "home"), fleetNode("env-spare", "spare")]
        fleet.home.discovery.withLock { $0 = fleetDiscovery(nodes, agent: "env-agent", inventoryComplete: false) }
        await fleet.root.discoverLinked()
        XCTAssertFalse(fleet.root.orbitOff)
        XCTAssertTrue(fleet.root.offersMachines)

        let view = draftView(fleet.root)
        let draft = view.draft
        draft.text = "Registry is degraded"
        await settle(view)
        XCTAssertEqual(draft.resolution, .machine(id: "env-agent", label: "agent"))
        XCTAssertTrue(view.destination === fleet.agent)
        XCTAssertTrue(view.canAttach)
        XCTAssertTrue(view.composer.limits.images)
        let chips = view.composer.trailing()
        XCTAssertEqual(chips.machineChip?.title, "agent")
        XCTAssertTrue(chips.modelChip.enabled)
        let sheet = try XCTUnwrap(view.modelPickerSheet)
        let saved = await sheet.store.saveDraftModel(draft, instanceId: "claude-work", model: "opus-5-6",
                                                     changes: ["effort": "low"])
        XCTAssertEqual(saved, .saved)
        let choice = try XCTUnwrap(draft.selection)
        let file = try attachFile(to: draft, in: fleet.agent)
        XCTAssertEqual(fleet.agentSession.client.attached.withLock { $0 }, [file.uploadId])

        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.agent)
        let sent = try XCTUnwrap(fleet.agentSession.client.submissions.withLock { $0.first })
        XCTAssertEqual(fleet.agentSession.client.submissions.withLock { $0.count }, 1)
        XCTAssertEqual(sent.target, .new(projectId: nil, selection: choice))
        XCTAssertEqual(sent.files.map(\.id), [file.uploadId])
        for elsewhere in [fleet.home, fleet.spareSession] {
            XCTAssertTrue(elsewhere.client.submissions.withLock { $0.isEmpty })
            XCTAssertTrue(elsewhere.client.attached.withLock { $0.isEmpty })
        }
    }

    /// The main connection drops long enough to show offline while a picked linked Node stays
    /// up: New chat still opens the kept draft, which launches only on that pick, and a fresh
    /// General draft can still pick it. Without a known fleet New chat stays closed offline.
    @MainActor
    func testNewChatStaysOpenOfflineWhileTheFleetOffersAnotherMachine() async throws {
        let fleet = Fleet(test: self)
        await fleet.root.discoverLinked()
        let view = draftView(fleet.root)
        view.draft.text = "For spare while home is down"
        await settle(view)
        view.machinePickerSheet.onSelect("env-spare")
        let draft = view.draft
        let file = try attachFile(to: draft, in: fleet.spare)

        var offline = FfiSessionState.machine("env-home", revision: 2, phase: .live(status: .reconnecting(attempt: 3)))
        offline.showsOffline = true
        fleet.root.handleState(offline)
        XCTAssertTrue(fleet.root.showsOffline)
        XCTAssertTrue(fleet.root.canStartGeneralThread, "the toolbar's New chat stays enabled")

        // The toolbar opens the same General route: the kept draft, still on spare.
        let reopened = draftView(fleet.root)
        XCTAssertTrue(reopened.draft === draft)
        XCTAssertEqual(reopened.composer.trailing().machineChip?.title, "spare")
        XCTAssertTrue(reopened.composer.canSend)
        let launchedResult = await reopened.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.spare)
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.map(\.files.first?.id) }, [file.uploadId])
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })
        XCTAssertTrue(fleet.agentSession.client.submissions.withLock { $0.isEmpty })

        // A fresh General draft can still pick the working Node.
        XCTAssertTrue(fleet.root.canStartGeneralThread)
        let fresh = draftView(fleet.root)
        XCTAssertFalse(fresh.draft === draft)
        fresh.draft.text = "Another for spare"
        await settle(fresh)
        fresh.machinePickerSheet.onSelect("env-spare")
        let freshResult = await fresh.submit(fresh.draft)
        XCTAssertTrue(try XCTUnwrap(freshResult).owner === fleet.spare)
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.count }, 2)
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })

        // No fleet known: offline closes New chat, as before.
        let unknown = Fleet(test: self)
        var down = FfiSessionState.machine("env-home", revision: 2, phase: .live(status: .reconnecting(attempt: 3)))
        down.showsOffline = true
        unknown.root.handleState(down)
        XCTAssertFalse(unknown.root.canStartGeneralThread)
    }

    /// A cold launch while only the primary's Conn Server is down: Orbit still lists it as the
    /// primary agent and a restored linked Node is live. No discovery ran this launch. The fleet
    /// is still read, the default is refused by name and a pick of the live Node launches there.
    @MainActor
    func testColdLaunchWithThePrimaryDownStillOffersTheLiveNode() async throws {
        let fleet = Fleet(test: self, agentId: "env-home")
        let down = FfiSessionState(revision: 2, connectionId: 2,
                                   phase: .failed(message: "Connection refused", detail: nil, retry: .primaryAgent),
                                   serverUrl: nil, environmentId: "env-home", offlineReady: false, showsOffline: true,
                                   hasConnected: false, identityEpoch: 1, failedTries: 3, startRetries: 0, inGrace: false)
        fleet.root.handleState(down)
        XCTAssertNil(fleet.root.status)
        XCTAssertTrue(fleet.root.showsOffline)
        XCTAssertTrue(fleet.root.machineNodes.isEmpty, "no discovery has run this launch")

        // A draft opened in the launch grace period, sent before any fleet answer.
        let view = draftView(fleet.root)
        let draft = view.draft
        draft.text = "Primary is down"
        await settle(view)
        XCTAssertEqual(draft.resolution, .unresolved)
        let refusedResult = await view.submit(draft)
        XCTAssertNil(refusedResult)
        XCTAssertEqual(draft.resolution, .machine(id: "env-home", label: "home"), "the fleet was read for Send")
        XCTAssertEqual(draft.error, "home is not connected. Your message is kept; send it again once home is back.")
        XCTAssertTrue(fleet.root.offersMachines)
        XCTAssertTrue(fleet.root.canStartGeneralThread, "New chat stays open: spare is up")
        XCTAssertEqual(fleet.root.machineAvailability(try XCTUnwrap(fleet.root.machineNodes.first {
            $0.node.serverId == "env-off" })), .turnedOff, "a disabled link stays off")
        for session in [fleet.home, fleet.agentSession, fleet.spareSession] {
            XCTAssertTrue(session.client.submissions.withLock { $0.isEmpty })
        }

        // The user picks the restored live Node: it launches there only.
        await settle(view)
        XCTAssertEqual(view.composer.trailing().machineChip?.title, "home")
        XCTAssertEqual(view.composer.trailing().machineChip?.available, false)
        view.machinePickerSheet.onSelect("env-spare")
        XCTAssertEqual(draft.machine, "env-spare")
        let launchedResult = await view.submit(draft)
        let launched = try XCTUnwrap(launchedResult)
        XCTAssertTrue(launched.owner === fleet.spare)
        XCTAssertEqual(fleet.spareSession.client.submissions.withLock { $0.map(\.text) }, ["Primary is down"])
        XCTAssertTrue(fleet.home.client.submissions.withLock { $0.isEmpty })
        XCTAssertTrue(fleet.agentSession.client.submissions.withLock { $0.isEmpty })
    }

    /// The primary connects while the first fleet lookup, begun offline, is still reading. The
    /// connected request joins it and reads again at once, so a newly granted Node links without
    /// waiting for the next poll; disabled links are passed on and stay off.
    @MainActor
    func testPrimaryConnectingDuringAnOfflineLookupLinksTheNewNodeAtOnce() async throws {
        let fleet = Fleet(test: self)
        let granted = fleetNode("env-new", "new")
        fleet.home.discovery.withLock {
            $0 = fleetDiscovery([fleetNode("env-home", "home"), granted, fleetNode("env-off", "off")],
                                agent: "env-home", targets: [granted.node])
        }
        var state = FfiSessionState(revision: 2, connectionId: 2,
                                    phase: .connecting(target: .primaryAgent), serverUrl: nil,
                                    environmentId: "env-home", offlineReady: false, showsOffline: false,
                                    hasConnected: false, identityEpoch: 1, failedTries: 0, startRetries: 0,
                                    inGrace: true)
        fleet.root.handleState(state)
        XCTAssertNil(fleet.root.status)

        fleet.home.hold.withLock { $0 = true }
        let offlineRead = Task { await fleet.root.discoverLinked() }
        await waitUntil { fleet.root.discovering }
        XCTAssertTrue(fleet.root.discovering)
        state.revision = 3
        state.phase = .live(status: .connected)
        state.hasConnected = true
        fleet.root.handleState(state)
        XCTAssertEqual(fleet.root.status, .connected)
        let connectedRead = Task { await fleet.root.discoverLinked() }
        fleet.home.hold.withLock { $0 = false }
        await offlineRead.value
        await connectedRead.value

        XCTAssertEqual(fleet.home.lookups.withLock { $0.count }, 2, "the connected request read again")
        XCTAssertTrue(fleet.home.lookups.withLock { $0 }.allSatisfy { $0.contains("env-off") })
        let linked = fleet.root.linked.values.filter { $0.fleetID == "env-new" }
        XCTAssertEqual(linked.count, 1, "the newly granted Node links without waiting for the poll")
        XCTAssertFalse(fleet.root.linked.values.contains { $0.fleetID == "env-off" }, "a disabled link stays off")
        XCTAssertEqual(fleet.root.machineNodes.map(\.node.serverId), ["env-home", "env-new", "env-off"])
        for child in linked { fleet.root.removeLinked(child.scope) }
    }
}
