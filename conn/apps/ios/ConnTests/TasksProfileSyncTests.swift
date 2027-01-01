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
    fileprivate nonisolated static let hubA = "https://hub.orbit#fleet-ca=aa"
    fileprivate nonisolated static let hubB = "https://hub.orbit#fleet-ca=bb"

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
        // An outage reads as Unreachable or as Hub (5xx), on either read.
        for (me, board) in [(FfiOrbitErrorReason.unreachable, FfiOrbitErrorReason.unreachable),
                            (.hub, .unreachable), (.unreachable, .hub)] {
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

/// The app's one follower of Orbit's notices: when the root store starts it anew, and what the
/// visible screen reads for it.
@MainActor
final class OrbitRealtimeTests: XCTestCase {
    /// The root store with a Tasks tab and a Pull requests page on its follower.
    @MainActor
    private final class App {
        let follower = FakeFollower()
        let orbit = FakeOrbit(profile: 42)
        let store = CoreStore(scope: "", session: QuietSession(noHandle: .init()))
        let tasks: TasksModel
        let pullRequests = WorkspacePullRequests(debounce: App.debounce)
        private(set) var pullRequestReads = 0
        private var page: Task<Void, Never>?
        private let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("orbit-realtime-tests-\(UUID().uuidString)", isDirectory: true)

        static let debounce = Duration.milliseconds(40)

        init() {
            store.realtime = OrbitRealtime(hub: follower.hub, coalescing: .milliseconds(20))
            let orbit = orbit
            tasks = TasksModel(
                realtime: store.realtime,
                bindingLoader: { try await orbit.me() },
                boundProfileLoader: { nil },
                tasksLoader: { try await orbit.board($0) },
                cacheDirectory: directory,
                debounce: App.debounce
            )
            store.pathChanged(available: true) // The path a monitor reports first is no change.
        }

        var taskReads: Int { orbit.with { $0.boardCalls } }
        var meReads: Int { orbit.with { $0.meCalls } }

        fileprivate func showPullRequests(holding gate: Gate? = nil) {
            page = Task { [self] in
                await pullRequests.show(following: store.realtime) { _ in
                    self.pullRequestReads += 1
                    await gate?.wait()
                    return try HubPullRequestPage.decode(#"{"entries":[],"truncated":false}"#)
                }
            }
        }

        func hidePullRequests() async {
            page?.cancel()
            await page?.value
            page = nil
        }

        /// Longer than a restart and the read after it take, so a read too many shows.
        func settle() async {
            try? await Task.sleep(for: .milliseconds(250))
            await tasks.settle()
        }

        func finish() async {
            tasks.disappear()
            await hidePullRequests()
            try? FileManager.default.removeItem(at: directory)
        }
    }

    /// The store's own connection, which these tests leave alone.
    private final class QuietSession: ConnSession, @unchecked Sendable {
        override func core() -> ConnCore? { nil }
        override func state() -> FfiSessionState {
            FfiSessionState(revision: 1, connectionId: 1, phase: .idle(message: nil), serverUrl: nil, environmentId: nil,
                            offlineReady: false, showsOffline: false, hasConnected: false, identityEpoch: 1,
                            failedTries: 0, startRetries: 0, inGrace: false)
        }
        override func foreground() {}
        override func background() {}
        override func finishBackground() async {}
        override func linkedNodes(primaryId: String, savedSessions: [FfiSavedSession], disabled: [String],
                                  demand: [String], instanceOptIn: [String]) async throws -> FfiLinkedDiscovery {
            throw FfiError.Orbit(message: "synthetic", reason: .unreachable)
        }
    }

    func testABurstOfNoticesReadsEachVisibleScreenOnce() async {
        let app = App()
        app.store.followHub()
        app.tasks.appear()
        app.showPullRequests()
        await app.settle()
        XCTAssertEqual(app.taskReads, 1)
        XCTAssertEqual(app.pullRequestReads, 1)
        for id in 0..<10 {
            app.follower.active?.onTasksChanged(taskId: Int64(id))
            app.follower.active?.onPullRequestsChanged()
        }
        await app.settle()
        XCTAssertEqual(app.taskReads, 2)
        XCTAssertEqual(app.pullRequestReads, 2)
        await app.finish()
    }

    func testReturnFromTheBackgroundRestartsOnceAndReadsOnce() async {
        for showsTasks in [true, false] {
            let app = App()
            app.store.followHub()
            app.store.followHub()
            app.follower.connect()
            if showsTasks { app.tasks.appear() } else { app.showPullRequests() }
            await app.settle()
            let reads = { showsTasks ? app.taskReads : app.pullRequestReads }
            XCTAssertEqual(app.follower.starts, 1)
            let before = reads()

            // Control Centre or an alert.
            app.store.handleScenePhase(.inactive)
            app.store.handleScenePhase(.active)
            app.store.followHub()
            await app.settle()
            XCTAssertEqual(app.follower.starts, 1, "inactive then active does nothing")
            XCTAssertEqual(app.follower.stops, 0)
            XCTAssertEqual(reads(), before)

            app.store.handleScenePhase(.inactive)
            app.store.handleScenePhase(.background)
            XCTAssertEqual(app.follower.stops, 1)
            XCTAssertNil(app.follower.active, "nothing follows in the background")
            app.store.pathChanged(available: true)
            app.store.followHub()
            await app.settle()
            XCTAssertEqual(app.follower.starts, 1, "and nothing starts there")

            // The path often changes while the app comes back.
            app.store.handleScenePhase(.inactive)
            app.store.handleScenePhase(.active)
            app.store.followHub()
            app.store.pathChanged(available: true)
            await app.settle()
            XCTAssertEqual(app.follower.starts, 2, "one restart")
            XCTAssertEqual(reads(), before, "the follower asks for the read, once it is connected")
            app.follower.connect()
            await app.settle()
            XCTAssertEqual(reads(), before + 1, "one full read")
            await app.finish()
        }
    }

    func testRepeatedPathChangesLeadToOneRestart() async {
        let app = App()
        app.store.followHub()
        app.follower.connect()
        app.tasks.appear()
        await app.settle()
        let before = app.taskReads

        app.store.pathChanged(available: false)
        await app.settle()
        XCTAssertEqual(app.follower.starts, 1, "a path that cannot be used restarts nothing")

        for _ in 0..<5 { app.store.pathChanged(available: true) }
        await app.settle()
        XCTAssertEqual(app.follower.starts, 2)
        app.follower.connect()
        await app.settle()
        XCTAssertEqual(app.taskReads, before + 1)

        // The background ends a restart that still waits.
        app.store.pathChanged(available: true)
        app.store.handleScenePhase(.background)
        await app.settle()
        XCTAssertEqual(app.follower.starts, 2)
        XCTAssertNil(app.follower.active)
        app.store.handleScenePhase(.active)
        await app.finish()
    }

    func testPollingBeforeLiveReadsTheVisibleScreenOnce() async {
        let app = App()
        app.store.followHub()
        app.tasks.appear()
        app.showPullRequests()
        await app.settle()
        app.follower.active?.onRealtimeStatus(status: .polling)
        await app.settle()
        XCTAssertEqual(app.taskReads, 1, "at launch the screen has just read")

        app.store.pathChanged(available: true)
        await app.settle()
        for status in [FfiTasksLiveStatus.connecting, .polling, .connecting, .polling] {
            app.follower.active?.onRealtimeStatus(status: status)
        }
        await app.settle()
        XCTAssertEqual(app.taskReads, 2)
        XCTAssertEqual(app.pullRequestReads, 2)

        app.follower.connect()
        await app.settle()
        XCTAssertEqual(app.taskReads, 3, "the new connection asks for its own full read")
        XCTAssertEqual(app.pullRequestReads, 3)

        // A connection lost later reads everything when it is back, not before.
        app.follower.active?.onRealtimeStatus(status: .polling)
        await app.settle()
        XCTAssertEqual(app.taskReads, 3)
        XCTAssertEqual(app.pullRequestReads, 3)
        await app.finish()
    }

    func testATabChangeNeverStopsTheFollowerAndAHiddenScreenReadsWhenItAppears() async {
        let app = App()
        app.store.followHub()
        app.follower.connect()
        app.tasks.appear()
        await app.settle()
        let before = app.taskReads

        app.tasks.disappear()
        app.showPullRequests()
        await app.settle()
        XCTAssertEqual(app.pullRequestReads, 1)
        app.follower.connect() // A full read, for the visible screen alone.
        await app.settle()
        XCTAssertEqual(app.taskReads, before, "a hidden screen reads nothing")
        XCTAssertEqual(app.pullRequestReads, 2)

        // A notice that still waits when the page leaves is not read for it.
        app.follower.active?.onPullRequestsChanged()
        await app.hidePullRequests()
        app.tasks.appear()
        await app.settle()
        XCTAssertEqual(app.taskReads, before + 1)
        XCTAssertEqual(app.pullRequestReads, 2)
        XCTAssertEqual(app.follower.starts, 1)
        XCTAssertEqual(app.follower.stops, 0)
        await app.finish()
    }

    func testAnOlderFollowerIsNotHeardAnyMore() async throws {
        let app = App()
        app.store.followHub()
        app.tasks.appear()
        await app.settle()
        let old = try XCTUnwrap(app.follower.active)
        func say() {
            old.onTasksChanged(taskId: nil)
            old.onRealtimeStatus(status: .polling)
            old.onRefused(reason: .accessRequired)
        }
        // Said just before the stop, and heard after it.
        say()
        app.store.handleScenePhase(.background)
        await app.settle()
        XCTAssertEqual(app.taskReads, 1)
        app.store.handleScenePhase(.active)
        await app.settle()
        XCTAssertEqual(app.follower.starts, 2)
        say()
        await app.settle()
        XCTAssertEqual(app.taskReads, 1)
        XCTAssertTrue(app.tasks.isLoaded, "its refusal is an old one")
        await app.finish()
    }

    func testARefusalShowsAndEachWayToAskAgainAllowsOneAttempt() async {
        let app = App()
        app.store.followHub()
        app.follower.connect()
        app.tasks.appear()
        app.showPullRequests()
        await app.settle()
        let before = (app.taskReads, app.pullRequestReads)

        app.follower.active?.onRefused(reason: .notANode)
        await app.settle()
        guard case let .failed(notice) = app.tasks.state else { return XCTFail("the tab shows the refusal") }
        XCTAssertEqual(notice.title, "This device is not an Orbit Node")
        XCTAssertEqual(app.pullRequests.failure, "This device is not an Orbit Node")
        XCTAssertEqual(app.taskReads, before.0, "nothing asks the Hub for it")
        XCTAssertEqual(app.pullRequestReads, before.1)
        XCTAssertEqual(app.follower.retries, 0)
        XCTAssertEqual(app.follower.starts, 1)

        await app.tasks.refresh()
        XCTAssertEqual(app.follower.retries, 1, "pull to refresh")
        app.store.pathChanged(available: true)
        await app.settle()
        XCTAssertEqual(app.follower.starts, 2, "another network")
        app.store.handleScenePhase(.background)
        app.store.handleScenePhase(.active)
        await app.settle()
        XCTAssertEqual(app.follower.starts, 3, "the return from the background")
        XCTAssertEqual(app.follower.retries, 1)
        await app.finish()
    }

    /// The Hub would answer here, so a read too many also takes the refusal off the screen.
    func testARestartIntoARefusalShowsItAndReadsNothingAfterIt() async {
        typealias Say = @MainActor (any OrbitListener) -> Void
        let polling: Say = { $0.onRealtimeStatus(status: .polling) }
        let refused: Say = { $0.onRefused(reason: .accessRequired) }
        // A notice from just before the refusal asks for a read as well.
        let notices: Say = { $0.onTasksChanged(taskId: nil); $0.onProfileChanged(); $0.onPullRequestsChanged() }
        for (order, said) in [("polling first", [polling, refused]), ("refusal first", [refused, polling]),
                              ("notices first", [notices, polling, refused]), ("notices last", [refused, notices, polling])] {
            for returns in [true, false] {
                let name = "\(order), \(returns ? "background" : "path")"
                let app = App()
                app.store.followHub()
                app.follower.connect()
                app.tasks.appear()
                app.showPullRequests()
                await app.settle()
                if returns {
                    app.store.handleScenePhase(.background)
                    app.store.handleScenePhase(.active)
                } else {
                    app.store.pathChanged(available: true)
                }
                await app.settle()
                XCTAssertEqual(app.follower.starts, 2, name)
                let before = [app.taskReads, app.meReads, app.pullRequestReads]

                if let listener = app.follower.active { for say in said { say(listener) } }
                await app.settle()
                XCTAssertEqual([app.taskReads, app.meReads, app.pullRequestReads], before, name)
                if case let .failed(notice) = app.tasks.state {
                    XCTAssertEqual(notice.title, "No access to Orbit", name)
                } else {
                    XCTFail("Tasks shows the refusal: \(name)")
                }
                XCTAssertEqual(app.pullRequests.failure, "No access to Orbit", name)

                // Once the Hub admits the device again, its notices count again.
                await app.tasks.refresh()
                XCTAssertEqual(app.follower.retries, 1, name)
                app.follower.connect()
                await app.settle()
                XCTAssertTrue(app.tasks.isLoaded, name)
                XCTAssertNil(app.pullRequests.failure, name)
                XCTAssertEqual(app.pullRequestReads, before[2] + 1, name)
                await app.finish()
            }
        }
    }

    /// Reads that run when the refusal comes do not take it off the screen, and lead to no further one.
    func testARefusalOutlivesTheReadsThatRunWhenItComes() async {
        let app = App()
        app.store.followHub()
        app.follower.connect()
        app.tasks.appear()
        await app.settle()
        let before = app.taskReads
        let gate = Gate()
        app.orbit.with { $0.boardGate = gate }
        app.tasks.read()
        app.tasks.read() // And once more after it.
        app.showPullRequests(holding: gate)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(app.taskReads, before + 1)
        XCTAssertEqual(app.pullRequestReads, 1)
        app.follower.active?.onRefused(reason: .notANode)
        try? await Task.sleep(for: .milliseconds(20))
        gate.open()
        await app.settle()
        XCTAssertFalse(app.tasks.isLoaded)
        XCTAssertEqual(app.pullRequests.failure, "This device is not an Orbit Node")
        XCTAssertFalse(app.pullRequests.loading)
        XCTAssertEqual(app.taskReads, before + 1)
        XCTAssertEqual(app.pullRequestReads, 1)
        await app.finish()
    }
}

/// The follower of one Hub client: a new listener replaces the old one. The test speaks for it.
@MainActor
final class FakeFollower {
    private(set) var active: (any OrbitListener)?
    private(set) var starts = 0
    private(set) var stops = 0
    private(set) var retries = 0

    var hub: OrbitRealtime.Hub {
        .init(
            start: { self.active = $0; self.starts += 1 },
            stop: { self.active = nil; self.stops += 1 },
            retry: { self.retries += 1 })
    }

    /// A new connection, which asks for a full read.
    func connect() {
        active?.onRealtimeStatus(status: .live)
        active?.onTasksChanged(taskId: nil)
        active?.onFleetChanged()
        active?.onProfileChanged()
        active?.onPullRequestsChanged()
    }
}

/// A Hub for one device: which Hub and profile it is bound to, its lists, and holds on reads.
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
        var meCalls = 0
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
        if let gate = with({ $0.meCalls += 1; return $0.meGate }) { await gate.wait() }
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
