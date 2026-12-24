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

/// The Tasks tab's kept list, realtime coalescing and Done paging, against a fake Orbit and a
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

    /// The ids kept on disk for `profile` (`nil`: unbound) on `hub`, or `nil` for no list.
    private func kept(hub: String = TasksCacheTests.hubA, profile: Int64?) -> [Int64]? {
        TasksCache(directory: directory)
            .read(scope: TasksScope(hub: hub, profileId: profile))?
            .tasks.map(\.id)
    }

    /// A tab that read `profile`'s list on `hub` (by default `[profile]`) once and kept it.
    private func keep(_ profile: Int64, hub: String = TasksCacheTests.hubA, rows: [Int64]? = nil) async {
        let orbit = FakeOrbit(profile: profile, hub: hub)
        if let rows { orbit.with { $0.rows[profile] = Self.list(rows) } }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        tab.stop()
        XCTAssertEqual(kept(hub: hub, profile: profile), rows ?? [profile])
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

    private func hold(_ orbit: FakeOrbit) -> (me: Gate, board: Gate) {
        let me = Gate(), board = Gate()
        orbit.with { $0.meGate = me; $0.boardGate = board }
        return (me, board)
    }

    // MARK: Drawing the kept list

    func testSameProfileFirstEntryDrawsAtOnceWhileBothTasksReadsAreHeld() async {
        await keep(42, rows: [1, 2])
        let orbit = FakeOrbit(profile: 42)
        let tab = model(orbit)
        await tab.binding.refresh() // The workspace asked when it opened.
        let held = hold(orbit)
        orbit.with { $0.boardError = TasksCacheTests.orbitError(.unreachable) }
        tab.appear()
        XCTAssertEqual(rows(tab), [1, 2], "the current profile's kept list draws at once")
        held.board.open()
        held.me.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [1, 2], "an unreachable Orbit keeps the kept rows")
        tab.stop()
    }

    func testFirstEntryAfterRebindDrawsOnlyTheCurrentProfile() async {
        for keptFor43 in [false, true] {
            try? FileManager.default.removeItem(at: directory)
            if keptFor43 { await keep(43) }
            await keep(42, rows: [1]) // 42 kept last.
            let orbit = FakeOrbit(profile: 43) // Rebound while the app was closed.
            orbit.with { $0.rows[42] = TasksCacheTests.list([1], done: [7], cursor: "older") }
            let tab = model(orbit)
            await tab.binding.refresh()
            let held = hold(orbit)
            tab.appear()
            if keptFor43 {
                XCTAssertEqual(rows(tab), [43], "only 43's kept list draws")
            } else {
                XCTAssertFalse(tab.isLoaded, "42's rows do not draw for 43")
            }
            XCTAssertNil(tab.doneNextCursor)
            held.me.open()
            held.board.open()
            await tab.settle()
            XCTAssertEqual(rows(tab), [43])
            XCTAssertEqual(kept(profile: 42), [1], "42's file is untouched")
            tab.stop()
        }
    }

    func testFirstEntryBeforeTheWorkspaceKnowsTheBindingTrustsNoKeptList() async {
        await keep(42)
        let orbit = FakeOrbit(profile: 43)
        let held = hold(orbit)
        let tab = model(orbit)
        tab.appear()
        XCTAssertFalse(tab.isLoaded, "the profile kept last is not taken as the current one")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [43])
        tab.stop()
    }

    func testReentryAfterRebindDropsThePreviousRowsAndCursor() async {
        await keep(43)
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.rows[42] = TasksCacheTests.list([42], done: [7], cursor: "older") }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        XCTAssertEqual(tab.doneNextCursor, "older")
        tab.disappear()

        orbit.with { $0.profile = 43 } // Rebound while another tab shows.
        await tab.binding.refresh() // The workspace's check names 43.
        let held = hold(orbit)
        tab.appear()
        XCTAssertEqual(rows(tab), [43], "only 43's kept list draws")
        XCTAssertNil(tab.doneNextCursor, "42's Done cursor is gone")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(kept(profile: 42), [42, 7], "42's file is untouched")
        tab.stop()
    }

    func testSameProfileReentryKeepsTheRowsWhileBothReadsAreHeld() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.rows[42] = TasksCacheTests.list([42], done: [7], cursor: "older") }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        tab.disappear() // A task opens, or another tab.

        let held = hold(orbit)
        tab.appear() // Back.
        XCTAssertEqual(rows(tab), [42], "the rows stay, no spinner")
        XCTAssertEqual(tab.doneNextCursor, "older")
        held.me.open()
        held.board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [42])
        tab.stop()
    }

    func testHubsSharingAnOriginKeepTheirOwnLists() async {
        await keep(42, hub: Self.hubA, rows: [1])
        let orbit = FakeOrbit(profile: 42, hub: Self.hubB) // Another Hub at the same address.
        let tab = model(orbit)
        await tab.binding.refresh()
        let board = Gate()
        orbit.with { $0.boardGate = board }
        tab.appear()
        XCTAssertFalse(tab.isLoaded, "the other Hub's list does not draw for the same profile id")
        board.open()
        await tab.settle()
        XCTAssertEqual(rows(tab), [42])
        XCTAssertEqual(kept(hub: Self.hubA, profile: 42), [1], "the first Hub's file is untouched")
        XCTAssertEqual(kept(hub: Self.hubB, profile: 42), [42])
        tab.stop()
    }

    func testRebindWithoutNoticeKeepsEachReadForItsOwnProfile() async {
        let orbit = FakeOrbit(profile: 42)
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        XCTAssertEqual(kept(profile: 42), [42])

        // Rebound by an admin: no profile notice, only the next poll, notice or pull.
        orbit.with { $0.profile = 43 }
        await tab.refresh()
        XCTAssertEqual(rows(tab), [43])
        XCTAssertEqual(kept(profile: 42), [42], "42's file is untouched")
        XCTAssertEqual(kept(profile: 43), [43], "the read is kept for the profile it was read for")
        tab.stop()
    }

    func testConfirmedRebindThenOfflineLaunchShowsNoPreviousRows() async {
        for keptFor43 in [false, true] {
            try? FileManager.default.removeItem(at: directory)
            if keptFor43 { await keep(43) }
            await keep(42)
            // The workspace opens on another tab; its check names 43.
            let away = model(FakeOrbit(profile: 43))
            await away.binding.refresh()

            let offline = FakeOrbit(profile: 43)
            offline.with {
                $0.meError = TasksCacheTests.orbitError(.unreachable)
                $0.boardError = TasksCacheTests.orbitError(.unreachable)
            }
            let tab = model(offline)
            tab.appear()
            await tab.settle()
            if keptFor43 {
                XCTAssertEqual(rows(tab), [43], "offline, only 43's kept list draws")
            } else {
                XCTAssertFalse(tab.isLoaded, "offline, 42's rows do not draw for 43")
            }
            XCTAssertEqual(kept(profile: 42), [42])
            tab.stop()
        }
    }

    func testOneGatewayOutageKeepsTheSnapshot() async {
        await keep(42, rows: [1, 2])
        // A 503 reads as Gateway on `/me` and as Unreachable on the list, and the other way round.
        for (me, board) in [(FfiOrbitErrorReason.gateway, FfiOrbitErrorReason.unreachable), (.unreachable, .gateway)] {
            let orbit = FakeOrbit(profile: 42)
            orbit.with { $0.meError = TasksCacheTests.orbitError(me); $0.boardError = TasksCacheTests.orbitError(board) }
            let tab = model(orbit)
            tab.appear()
            await tab.settle()
            XCTAssertEqual(rows(tab), [1, 2], "\(me) on /me and \(board) on the list keep the rows")
            tab.stop()
        }
        XCTAssertEqual(kept(profile: 42), [1, 2])
    }

    func testCorruptCacheIsDiscarded() async throws {
        await keep(42, rows: [1])
        let files = (FileManager.default.enumerator(at: directory, includingPropertiesForKeys: nil)?
            .compactMap { $0 as? URL } ?? [])
            .filter { $0.lastPathComponent.hasPrefix("tasks-") }
        XCTAssertEqual(files.count, 1)
        try Data("{not json".utf8).write(to: files[0])

        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.rows[42] = TasksCacheTests.list([3]) }
        let tab = model(orbit)
        await tab.binding.refresh()
        XCTAssertTrue(isLoading(tab), "a corrupt file draws nothing")
        XCTAssertFalse(FileManager.default.fileExists(atPath: files[0].path), "and is deleted")
        tab.appear()
        await tab.settle()
        XCTAssertEqual(rows(tab), [3])
        tab.stop()
    }

    // MARK: Refusals

    func testPermanentErrorForgetsTheKeptList() async {
        await keep(42, rows: [1])
        let orbit = FakeOrbit(profile: 42)
        orbit.with { $0.boardError = TasksCacheTests.orbitError(.accessRequired) }
        let tab = model(orbit)
        await tab.binding.refresh()
        tab.appear()
        XCTAssertEqual(rows(tab), [1])
        await tab.settle()
        guard case let .failed(notice) = tab.state else { return XCTFail("revoked access fails") }
        XCTAssertEqual(notice.title, "No access to Orbit")
        XCTAssertNil(kept(profile: 42), "the stale rows are gone from disk too")
        tab.stop()
    }

    func testRefusedMeForgetsTheListEvenWhenTheListAnswers() async {
        await keep(42, rows: [1])
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.meError = TasksCacheTests.orbitError(.extensionDisabled)
            $0.rows[42] = TasksCacheTests.list([2])
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        guard case .failed = tab.state else { return XCTFail("a refused /me fails the tab") }
        XCTAssertNil(kept(profile: 42), "the kept list is gone, and the answered list was not kept")
        tab.stop()
    }

    func testRefusedMeWithAnsweredPageForgetsTheList() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.rows[42] = TasksCacheTests.list([1], done: [9], cursor: "p2")
            $0.pages["p2"] = FfiPhoneDonePage(tasks: [TasksCacheTests.task(8, .done, .completed)], nextCursor: nil, laneCounts: nil)
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        orbit.with { $0.meError = TasksCacheTests.orbitError(.extensionDisabled) }
        await tab.loadMoreDone()
        guard case .failed = tab.state else { return XCTFail("a refused /me fails the tab") }
        XCTAssertNil(tab.doneNextCursor, "the page did not advance stale rows")
        XCTAssertNil(kept(profile: 42))
        tab.stop()
    }

    func testRecoveryAfterRefusalDrawsAtTheNextLaunch() async {
        let orbit = FakeOrbit(profile: 42)
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        orbit.with { $0.boardError = TasksCacheTests.orbitError(.extensionDisabled) }
        await tab.refresh()
        XCTAssertNil(kept(profile: 42), "Tasks turned off forgets the list")
        orbit.with { $0.boardError = nil } // Turned on again, same profile.
        await tab.refresh()
        XCTAssertEqual(rows(tab), [42])
        tab.stop()

        let cold = model(orbit)
        await cold.binding.refresh()
        let held = hold(orbit)
        cold.appear()
        XCTAssertEqual(rows(cold), [42], "the recovered list draws at once, both Tasks reads held")

        let offline = FakeOrbit(profile: 42)
        offline.with {
            $0.meError = TasksCacheTests.orbitError(.unreachable)
            $0.boardError = TasksCacheTests.orbitError(.unreachable)
        }
        let away = model(offline)
        away.appear()
        await away.settle()
        XCTAssertEqual(rows(away), [42], "offline, the recovered list is found again")
        held.me.open()
        held.board.open()
        await cold.settle()
        cold.stop()
        away.stop()
    }

    func testRefusedDetailForgetsTheListAndBackShowsNoStaleRows() async {
        await keep(42, rows: [1])
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.boardError = TasksCacheTests.orbitError(.unreachable)
            $0.detailError = TasksCacheTests.orbitError(.notFound)
        }
        let tab = model(orbit)
        await tab.binding.refresh()
        tab.appear()
        await tab.settle()
        tab.disappear() // The record opens.
        _ = try? await tab.detail(for: 1)
        XCTAssertEqual(rows(tab), [1], "a missing task leaves the list")
        XCTAssertEqual(kept(profile: 42), [1])

        orbit.with { $0.detailError = TasksCacheTests.orbitError(.extensionDisabled) }
        do {
            _ = try await tab.detail(for: 1)
            XCTFail("the refusal reaches the record")
        } catch {}
        XCTAssertNil(kept(profile: 42), "the refused list is gone from disk")

        let board = Gate()
        orbit.with { $0.boardGate = board }
        tab.appear() // Back.
        XCTAssertFalse(tab.isLoaded, "Back draws no revoked rows")
        let next = model(orbit)
        await next.binding.refresh()
        next.appear()
        XCTAssertFalse(next.isLoaded, "nor does the next launch")
        board.open()
        await tab.settle()
        await next.settle()
        tab.stop()
        next.stop()
    }

    func testRefusedPageForgetsTheListAndUnreachablePageKeepsTheRow() async {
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
        XCTAssertEqual(kept(profile: 42), [1, 9])

        orbit.with { $0.pageError = TasksCacheTests.orbitError(.extensionDisabled) }
        await tab.loadMoreDone()
        guard case let .failed(notice) = tab.state else { return XCTFail("a refused page fails") }
        XCTAssertEqual(notice.title, "Tasks are turned off in Orbit")
        XCTAssertNil(kept(profile: 42), "the refused list is gone from disk")
        tab.stop()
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
        XCTAssertEqual(kept(profile: 42), [1, 5, 4, 3, 2], "the page is kept with the list")

        orbit.with { $0.rows[42] = TasksCacheTests.list([], done: [5, 4, 3, 2, 1]) }
        await tab.refresh()
        XCTAssertEqual(orbit.with { $0.throughs }, [nil, 2], "the refresh reads Done down to the oldest row shown")
        XCTAssertEqual(rows(tab, .done), [5, 4, 3, 2, 1], "the task that ended in the loaded range shows")
        tab.stop()
    }

    func testPageAfterRebindIsNotAddedToThePreviousProfilesRows() async {
        let orbit = FakeOrbit(profile: 42)
        orbit.with {
            $0.rows[42] = TasksCacheTests.list([], done: [9], cursor: "p2")
            $0.pages["p2"] = FfiPhoneDonePage(tasks: [TasksCacheTests.task(8, .done, .completed)], nextCursor: nil, laneCounts: nil)
        }
        let tab = model(orbit)
        tab.appear()
        await tab.settle()
        orbit.with { $0.profile = 43 }
        await tab.loadMoreDone()
        await tab.settle()
        XCTAssertEqual(rows(tab, .done), [], "43's list replaces 42's rows")
        XCTAssertEqual(rows(tab), [43])
        XCTAssertEqual(kept(profile: 42), [9], "42's file keeps no page read for 43")
        tab.stop()
    }
}

/// A Gateway for one device: which Hub and profile it is bound to, its lists, and holds on reads.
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
        let gate = with { state -> Gate? in
            state.boardCalls += 1
            state.active += 1
            if state.active > 1 { state.overlapped += 1 }
            state.throughs.append(through)
            return state.boardGate
        }
        defer { with { $0.active -= 1 } }
        if let gate { await gate.wait() }
        return try with { state in
            if let error = state.boardError { throw error }
            let id = state.profile ?? 0
            return state.rows[id] ?? TasksCacheTests.list([id])
        }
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

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0

    @discardableResult
    func increment() -> Int {
        lock.lock()
        defer { lock.unlock() }
        count += 1
        return count
    }

    func decrement() {
        lock.lock()
        defer { lock.unlock() }
        count -= 1
    }

    var value: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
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

    func append(_ item: T) {
        lock.lock()
        defer { lock.unlock() }
        items.append(item)
    }

    var all: [T] {
        lock.lock()
        defer { lock.unlock() }
        return items
    }
}
