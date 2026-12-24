import XCTest
@testable import Conn

final class TasksProfileSyncTests: XCTestCase {
    private static func sampleBoundProfile(version: Int64) -> FfiOrbitBoundProfile {
        FfiOrbitBoundProfile(
            profile: FfiOrbitProfile(
                id: 42,
                name: "Nick",
                settingsVersion: version,
                updatedAt: "2026-12-02T10:00:00Z"
            ),
            settings: FfiOrbitProfileSettings(
                profileId: 42,
                version: version,
                updatedAt: "2026-12-02T10:00:00Z",
                workspaces: [],
                appearance: nil
            )
        )
    }

    /// When `/me` reports the device is no longer bound to a profile, `boundProfile()` succeeds
    /// with `nil` and `TasksModel` must clear `boundProfile` instead of keeping stale settings;
    /// transient errors must preserve the previous value.
    @MainActor
    func testBoundProfileClearsWhenUnboundAndPreservesOnError() async {
        enum StubError: Error { case transient }
        let results = LockedBox<Result<FfiOrbitBoundProfile?, Error>>([
            .success(Self.sampleBoundProfile(version: 7)),
            .failure(StubError.transient),
            .success(nil),
        ])
        let model = TasksModel(boundProfileLoader: {
            try results.next().get()
        })

        // 1. Initial bound profile loads.
        await model.loadBoundProfile()
        XCTAssertEqual(model.boundProfile?.profile.id, 42)
        XCTAssertEqual(model.boundProfile?.settings.version, 7)

        // 2. Transient error preserves the previous bound profile.
        await model.loadBoundProfile()
        XCTAssertEqual(model.boundProfile?.profile.id, 42)
        XCTAssertEqual(model.boundProfile?.settings.version, 7)

        // 3. Unbound (`Ok(nil)`) clears `boundProfile` to `nil`.
        await model.loadBoundProfile()
        XCTAssertNil(model.boundProfile)
    }
}

/// The Tasks tab's saved list, realtime coalescing and Done paging, against a fake Orbit and a
/// temporary Caches directory.
@MainActor
final class TasksCacheTests: XCTestCase {
    private var directory: URL!
    fileprivate nonisolated static let hubA = "https://gateway.orbit#fleet-ca=aa"
    fileprivate nonisolated static let hubB = "https://gateway.orbit#fleet-ca=bb"

    override func setUp() async throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tasks-cache-tests-\(UUID().uuidString)", isDirectory: true)
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: directory)
    }

    fileprivate nonisolated static func task(_ id: Int64, _ lane: FfiTaskLane, _ status: FfiTaskStatus = .running) -> FfiTaskSummary {
        FfiTaskSummary(
            id: id, title: "Task \(id)", status: status, statusText: "Status", lane: lane,
            label: nil, labelTone: nil, cardDetail: "", instanceId: nil, needsAttention: false,
            attention: nil, todoReadiness: nil, startWaiting: nil, startRequestedAt: nil, hub: nil,
            project: FfiTaskProject(id: 1, slug: "demo", name: "Demo", code: nil),
            workspace: nil, environment: .notStarted, pullRequest: nil,
            subtaskCounts: FfiSubtaskCounts(total: 0, todo: 0, running: 0, completed: 0, failed: 0, cancelled: 0),
            createdAt: "2026-12-01T10:00:00Z", updatedAt: "2026-12-01T11:00:00Z", lastActivityAt: nil
        )
    }

    fileprivate nonisolated static func list(_ ids: [Int64], done: [Int64] = [], cursor: String? = nil,
                                             counts: FfiTaskLaneCounts? = nil) -> FfiPhoneTasks {
        FfiPhoneTasks(
            tasks: ids.map { task($0, .inProgress) } + done.map { task($0, .done, .completed) },
            runningDurationsMs: [:], laneCounts: counts, doneNextCursor: cursor
        )
    }

    fileprivate nonisolated static func orbitError(_ reason: FfiOrbitErrorReason) -> FfiError {
        .Orbit(message: "synthetic", reason: reason)
    }

    private func model(_ orbit: FakeOrbit) -> TasksModel {
        TasksModel(
            bindingLoader: { try await orbit.me() },
            tasksLoader: { try await orbit.board($0) },
            moreDoneLoader: { try await orbit.page($0) },
            detailLoader: { try await orbit.detail($0) },
            cacheDirectory: directory,
            debounce: .zero
        )
    }

    /// The ids of the saved list, or `nil` when none is saved.
    private var saved: [Int64]? {
        TasksCache(directory: directory).load()?.list.tasks.map(\.id)
    }

    /// A tab that read `profile`'s list (by default `[profile]`) once and saved it.
    private func keep(_ profile: Int64, rows: FfiPhoneTasks? = nil) async {
        let orbit = FakeOrbit(profile: profile)
        if let rows { orbit.with { $0.rows[profile] = rows } }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        tab.disappear()
        XCTAssertNotNil(saved)
    }

    private func rows(_ model: TasksModel, _ lane: FfiTaskLane = .inProgress, query: String = "") -> [Int64] {
        let previous = model.lane
        model.lane = lane
        defer { model.lane = previous }
        return model.view(query: query).rows.map(\.id)
    }

    private func isLoading(_ model: TasksModel) -> Bool {
        if case .loading = model.state { return true }
        return false
    }

    private func hold(_ orbit: FakeOrbit, me holdMe: Bool = true) -> (me: Gate, board: Gate) {
        let me = Gate(), board = Gate()
        orbit.with {
            if holdMe { $0.meGate = me }
            $0.boardGate = board
        }
        return (me, board)
    }

    /// Lets held reads move until `done` holds (bounded, no wall clock).
    private func yield(until done: () -> Bool) async {
        for _ in 0..<100_000 where !done() { await Task.yield() }
    }

    // MARK: Showing the saved list

    func testColdLaunchIntoTasksShowsTheSavedListWithAllReadsHeld() async {
        await keep(42, rows: TasksCacheTests.list([1, 2]))
        let orbit = FakeOrbit(profile: 42)
        let held = hold(orbit)
        let tab = model(orbit)
        tab.appear()
        XCTAssertEqual(rows(tab), [1, 2], "the saved list shows before any request answers")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [42], "and is refreshed behind it")
        tab.disappear()
    }

    func testNothingSavedShowsTheSpinner() async {
        let orbit = FakeOrbit(profile: 42)
        let held = hold(orbit)
        let tab = model(orbit)
        tab.appear()
        XCTAssertTrue(isLoading(tab), "a spinner only when there is no list")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [42])
        tab.disappear()
    }

    func testTabReturnShowsTheListWithAllReadsHeld() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.rows[42] = TasksCacheTests.list([42], done: [7], cursor: "older") }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        tab.disappear() // Another tab, or a task's record.

        let held = hold(orbit)
        tab.appear() // Back.
        XCTAssertEqual(rows(tab), [42], "the list stays, no spinner")
        XCTAssertEqual(tab.doneNextCursor, "older")
        held.me.open()
        held.board.open()
        await tab.settle()
        tab.disappear()
    }

    func testCorruptSavedListIsDiscarded() async throws {
        await keep(42)
        try Data("{not json".utf8).write(to: directory.appendingPathComponent("tasks.json"))
        let orbit = FakeOrbit(profile: 42)
        let held = hold(orbit)
        let tab = model(orbit)
        tab.appear()
        XCTAssertTrue(isLoading(tab), "a corrupt file shows nothing")
        XCTAssertNil(saved, "and is deleted")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [42])
        tab.disappear()
    }

    // MARK: Another Hub or profile

    func testMeNamingAnotherProfileClearsAtOnceWhileTheBoardIsHeld() async {
        for (profile, hub) in [(Int64(43), TasksCacheTests.hubA), (42, TasksCacheTests.hubB)] {
            try? FileManager.default.removeItem(at: directory)
            await keep(42, rows: TasksCacheTests.list([42], done: [7], cursor: "older"))
            let orbit = FakeOrbit(profile: profile, hub: hub) // Switched while the app was closed.
            let held = hold(orbit, me: false)
            let tab = model(orbit)
            tab.appear()
            XCTAssertEqual(rows(tab), [42], "until the app learns of the switch, the old list shows")
            await yield { !tab.isLoaded }
            XCTAssertEqual(rows(tab), [], "/me names another binding: the rows go at once")
            XCTAssertNil(tab.doneNextCursor, "with the Done cursor")
            XCTAssertNil(saved, "and the saved copy, while the board is still held")
            held.board.open()
            await tab.settle()
            XCTAssertEqual(rows(tab), [profile])
            XCTAssertEqual(saved, [profile])
            tab.disappear()
        }
    }

    func testLateAnswerForTheOldProfileDoesNotBringItBack() async {
        let orbit = FakeOrbit(profile: 42)
        let tab = model(orbit)
        tab.appear()
        await tab.settle()

        let held = hold(orbit, me: false)
        let pull = Task { await tab.refresh() } // The board answers for 42, later.
        await yield { orbit.with { $0.boardCalls } == 2 }
        tab.disappear()
        orbit.with { $0.profile = 43 } // Rebound.
        tab.appear() // Its `/me` names 43.
        await yield { !tab.isLoaded }
        XCTAssertNil(saved)
        held.board.open() // 42's late list, then the read for 43.
        await pull.value
        await tab.settle()
        XCTAssertEqual(rows(tab), [43], "42's late list never shows")
        XCTAssertEqual(saved, [43], "nor is it saved")
        tab.disappear()
    }

    // MARK: Refusals and outages

    func testPermanentRefusalClearsTheList() async {
        for refusal in [TasksCacheTests.orbitError(.accessRequired), TasksCacheTests.orbitError(.notANode)] {
            await keep(42, rows: TasksCacheTests.list([1]))
            let orbit = FakeOrbit(profile: 42)
            orbit.with { $0.boardError = refusal }
            let tab = model(orbit)
            tab.appear()
            XCTAssertEqual(rows(tab), [1])
            await tab.settle()
            guard case .failed = tab.state else { return XCTFail("a refusal fails the tab") }
            XCTAssertNil(saved, "the saved copy is gone too")
            tab.disappear()
        }
    }

    func testRefusedMeClearsEvenWhenTheListAnswers() async {
        await keep(42, rows: TasksCacheTests.list([1]))
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.meError = TasksCacheTests.orbitError(.extensionDisabled) }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        guard case .failed = tab.state else { return XCTFail("a refused /me fails the tab") }
        XCTAssertNil(saved, "the answered list is not saved")
        tab.disappear()
    }

    func testUnreachableHubKeepsTheList() async {
        await keep(42, rows: TasksCacheTests.list([1, 2]))
        // An outage reads as Unreachable or as Gateway (5xx), on either read.
        for (me, board) in [(FfiOrbitErrorReason.unreachable, FfiOrbitErrorReason.unreachable),
                            (.gateway, .unreachable), (.unreachable, .gateway)] {
            let orbit = FakeOrbit(profile: 42)
            orbit.with { $0.meError = TasksCacheTests.orbitError(me); $0.boardError = TasksCacheTests.orbitError(board) }
            let tab = model(orbit)
            tab.appear()
            await tab.settle()
            XCTAssertEqual(rows(tab), [1, 2], "\(me) on /me and \(board) on the list keep the rows")
            XCTAssertEqual(saved, [1, 2])
            tab.disappear()
        }
    }

    func testRefusedDetailClearsTheListAndBackShowsNoStaleRows() async {
        await keep(42, rows: TasksCacheTests.list([1]))
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.boardError = TasksCacheTests.orbitError(.unreachable)
            $0.detailError = TasksCacheTests.orbitError(.notFound)
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        tab.disappear() // The record opens.
        _ = try? await tab.detail(for: 1)
        XCTAssertEqual(rows(tab), [1], "a missing task leaves the list")
        XCTAssertEqual(saved, [1])

        orbit.with { $0.detailError = TasksCacheTests.orbitError(.extensionDisabled) }
        do {
            _ = try await tab.detail(for: 1)
            XCTFail("the refusal reaches the record")
        } catch {}
        XCTAssertNil(saved, "the refused list is gone from disk")
        tab.appear() // Back.
        XCTAssertFalse(tab.isLoaded, "Back shows no revoked rows")
        await tab.settle()
        tab.disappear()
    }

    func testRefusedPageClearsTheListAndUnreachablePageKeepsTheRow() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.rows[42] = TasksCacheTests.list([1], done: [9], cursor: "p2")
            $0.pageError = TasksCacheTests.orbitError(.unreachable)
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        await tab.loadMoreDone()
        XCTAssertEqual(tab.doneNextCursor, "p2", "an unreachable page keeps Load more")
        XCTAssertEqual(rows(tab, .done), [9])
        XCTAssertEqual(saved, [1, 9])

        orbit.with { $0.pageError = TasksCacheTests.orbitError(.extensionDisabled) }
        await tab.loadMoreDone()
        guard case let .failed(notice) = tab.state else { return XCTFail("a refused page fails") }
        XCTAssertEqual(notice.title, "Tasks are turned off in Orbit")
        XCTAssertNil(saved, "the refused list is gone from disk")
        tab.disappear()
    }

    // MARK: Reading once

    func testRealtimeBurstReadsOnce() async {
        let orbit = FakeOrbit(profile: 42)
        let tab = model(orbit)
        for _ in 0..<10 { tab.invalidate() }
        await tab.settle()
        XCTAssertEqual(orbit.with { $0.boardCalls }, 1, "a burst of notices reads once")
    }

    func testNoticesDuringPullToRefreshReadOnceMoreNeverAlongside() async {
        let orbit = FakeOrbit(profile: 42)
        let gate = Gate()
        orbit.with { $0.boardGate = gate }
        let tab = model(orbit)
        let manual = Task { await tab.refresh() }
        while orbit.with({ $0.boardCalls }) == 0 { await Task.yield() }
        orbit.with { $0.boardGate = nil }
        for _ in 0..<5 {
            tab.invalidate()
            await tab.pendingInvalidation?.value
        }
        XCTAssertEqual(orbit.with { $0.boardCalls }, 1, "no second read starts while one runs")
        gate.open()
        await manual.value
        await tab.settle()
        XCTAssertEqual(orbit.with { $0.boardCalls }, 2, "the notices read once more after the pull")
        XCTAssertEqual(orbit.with { $0.overlapped }, 0, "never two reads at once")
    }

    // MARK: Lanes and Done pages

    func testLaneTotalsCountUnlessSearching() async {
        let counts = FfiTaskLaneCounts(backlog: 3, todo: 2, inProgress: 1, done: 120)
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.rows[42] = TasksCacheTests.list([1], done: [9], cursor: "p2", counts: counts) }
        let tab = model(orbit)
        await tab.refresh()
        tab.lane = .done
        let unfiltered = tab.view(query: "")
        XCTAssertEqual(unfiltered.lanes.map(\.count), [1, 2, 3, 120])
        XCTAssertEqual(unfiltered.subtitle, "Done · 120")
        XCTAssertEqual(tab.view(query: "Task 9").lanes.map(\.count), [0, 0, 0, 1])
        XCTAssertEqual(tab.view(query: "#").lanes.map(\.count), [1, 0, 0, 1], "a typed # counts loaded rows")
    }

    func testLoadMoreAppendsNewDoneRowsAndRefreshRereadsTheLoadedRange() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            // Task 1 is open; it ends after the user loaded every Done page.
            $0.rows[42] = TasksCacheTests.list([1], done: [5, 4], cursor: "below-4")
            $0.pages["below-4"] = FfiPhoneDonePage(
                tasks: [TasksCacheTests.task(4, .done, .completed), TasksCacheTests.task(3, .done, .completed),
                        TasksCacheTests.task(2, .done, .completed)],
                nextCursor: nil, laneCounts: nil
            )
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        XCTAssertEqual(tab.doneNextCursor, "below-4")
        await tab.loadMoreDone()
        XCTAssertEqual(orbit.with { $0.cursors }, ["below-4"])
        XCTAssertEqual(rows(tab, .done), [5, 4, 3, 2], "a Done task already shown is not repeated")
        XCTAssertNil(tab.doneNextCursor, "the last page hides Load more")
        XCTAssertEqual(saved, [1, 5, 4, 3, 2], "the page is saved with the list")

        orbit.with { $0.rows[42] = TasksCacheTests.list([], done: [5, 4, 3, 2, 1]) }
        await tab.refresh()
        XCTAssertEqual(orbit.with { $0.throughs }, [nil, 2], "the refresh reads Done down to the oldest row shown")
        XCTAssertEqual(rows(tab, .done), [5, 4, 3, 2, 1], "the task that ended in the loaded range shows")
        tab.disappear()
    }
}

/// A Gateway for one device: which Hub and profile it is bound to, its lists, and holds on reads.
/// A held board answers with the list of the profile bound when it was asked.
private final class FakeOrbit: @unchecked Sendable {
    struct State {
        var profile: Int64?
        var hub: String
        var rows: [Int64: FfiPhoneTasks] = [:]
        var pages: [String: FfiPhoneDonePage] = [:]
        var meError: FfiError?
        var boardError: FfiError?
        var pageError: FfiError?
        var detailError: FfiError = TasksCacheTests.orbitError(.unreachable)
        var meGate: Gate?
        var boardGate: Gate?
        var boardCalls = 0
        var active = 0
        var overlapped = 0
        var throughs: [Int64?] = []
        var cursors: [String] = []
    }

    private let lock = NSLock()
    private var state: State

    init(profile: Int64?, hub: String = TasksCacheTests.hubA) {
        state = State(profile: profile, hub: hub)
    }

    @discardableResult
    func with<T>(_ body: (inout State) throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try body(&state)
    }

    func me() async throws -> FfiOrbitBinding {
        if let gate = with({ $0.meGate }) { await gate.wait() }
        return try with { state in
            if let error = state.meError { throw error }
            return FfiOrbitBinding(hubIdentity: state.hub, profileId: state.profile)
        }
    }

    func board(_ through: Int64?) async throws -> FfiPhoneTasks {
        let (gate, answer) = with { state -> (Gate?, Result<FfiPhoneTasks, FfiError>) in
            state.boardCalls += 1
            state.active += 1
            if state.active > 1 { state.overlapped += 1 }
            state.throughs.append(through)
            if let error = state.boardError { return (state.boardGate, .failure(error)) }
            let id = state.profile ?? 0
            return (state.boardGate, .success(state.rows[id] ?? TasksCacheTests.list([id])))
        }
        defer { with { $0.active -= 1 } }
        if let gate { await gate.wait() }
        return try answer.get()
    }

    func page(_ cursor: String) async throws -> FfiPhoneDonePage {
        try with { state in
            state.cursors.append(cursor)
            if let error = state.pageError { throw error }
            return state.pages[cursor] ?? FfiPhoneDonePage(tasks: [], nextCursor: nil, laneCounts: nil)
        }
    }

    func detail(_ id: Int64) async throws -> FfiTaskDetail {
        throw with { $0.detailError }
    }
}

/// Holds a stub read until the test opens it.
private final class Gate: @unchecked Sendable {
    private let lock = NSLock()
    private var opened = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        await withCheckedContinuation { continuation in
            lock.lock()
            if opened {
                lock.unlock()
                continuation.resume()
            } else {
                waiters.append(continuation)
                lock.unlock()
            }
        }
    }

    func open() {
        lock.lock()
        opened = true
        let waiting = waiters
        waiters = []
        lock.unlock()
        waiting.forEach { $0.resume() }
    }
}

private final class LockedBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var items: [T]

    init(_ items: [T]) {
        self.items = items
    }

    func next() -> T {
        lock.lock()
        defer { lock.unlock() }
        return items.removeFirst()
    }
}
