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

/// The Tasks tab's kept list, realtime coalescing and Done paging, against stub loaders and a
/// temporary Caches directory.
@MainActor
final class TasksCacheTests: XCTestCase {
    private var directory: URL!

    override func setUp() async throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("tasks-cache-tests-\(UUID().uuidString)", isDirectory: true)
    }

    override func tearDown() async throws {
        try? FileManager.default.removeItem(at: directory)
    }

    nonisolated private static func task(_ id: Int64, _ lane: FfiTaskLane, _ status: FfiTaskStatus = .running) -> FfiTaskSummary {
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

    nonisolated private static func list(_ ids: [Int64], done: [Int64] = [], cursor: String? = nil,
                                         counts: FfiTaskLaneCounts? = nil) -> FfiPhoneTasks {
        FfiPhoneTasks(
            tasks: ids.map { task($0, .inProgress) } + done.map { task($0, .done, .completed) },
            runningDurationsMs: [:], laneCounts: counts, doneNextCursor: cursor
        )
    }

    nonisolated private static func profile(_ id: Int64) -> FfiOrbitProfile {
        FfiOrbitProfile(id: id, name: "Synthetic", settingsVersion: 1, updatedAt: "2026-12-02T10:00:00Z")
    }

    nonisolated private static func bound(_ id: Int64) -> FfiOrbitBoundProfile {
        FfiOrbitBoundProfile(
            profile: profile(id),
            settings: FfiOrbitProfileSettings(profileId: id, version: 1, updatedAt: "2026-12-02T10:00:00Z",
                                              workspaces: [], appearance: nil)
        )
    }

    nonisolated private static func orbitError(_ reason: FfiOrbitErrorReason) -> FfiError {
        .Orbit(message: "synthetic", reason: reason)
    }

    nonisolated private static let offline: @Sendable (Int64?) async throws -> FfiPhoneTasks = { _ in
        throw orbitError(.unreachable)
    }

    private func model(
        gateway: String = "https://gateway.invalid",
        binding: @escaping @Sendable () async throws -> FfiOrbitProfile? = { nil },
        boundProfile: FfiOrbitBoundProfile? = nil,
        tasks: @escaping @Sendable (Int64?) async throws -> FfiPhoneTasks,
        moreDone: @escaping @Sendable (String) async throws -> FfiPhoneDonePage = { _ in throw TasksCacheTests.orbitError(.unreachable) },
        detail: @escaping @Sendable (Int64) async throws -> FfiTaskDetail = { _ in throw TasksCacheTests.orbitError(.unreachable) },
        debounce: Duration = .zero
    ) -> TasksModel {
        TasksModel(
            bindingLoader: binding,
            boundProfileLoader: { boundProfile },
            tasksLoader: tasks,
            moreDoneLoader: moreDone,
            detailLoader: detail,
            cacheDirectory: directory,
            gateway: gateway,
            debounce: debounce
        )
    }

    /// The ids kept on disk for `profile` (`nil`: unbound) on `gateway`, or `nil` for no list.
    private func kept(gateway: String = "https://gateway.invalid", profile: Int64?) -> [Int64]? {
        TasksCache(directory: directory, gateway: gateway)
            .read(scope: profile.map { String($0) } ?? "none")?
            .tasks.map(\.id)
    }

    private func rows(_ model: TasksModel, _ lane: FfiTaskLane, query: String = "") -> [Int64] {
        let previous = model.lane
        model.lane = lane
        defer { model.lane = previous }
        return model.view(query: query).rows.map(\.id)
    }

    private func isLoading(_ model: TasksModel) -> Bool {
        if case .loading = model.state { return true }
        return false
    }

    /// Keeps `ids` for profile 42 (`/me` confirmed) and remembers 42 as the last profile.
    private func keep(_ ids: [Int64], profile: Int64? = 42) async {
        let first = model(binding: { profile.map(Self.profile) }, tasks: { _ in Self.list(ids) })
        await first.resolveBinding()
        await first.refresh()
        XCTAssertEqual(kept(profile: profile), ids)
    }

    func testKeptListDrawsAtAppearWhileBothReadsAreHeld() async {
        await keep([1, 2])
        let me = Gate()
        let board = Gate()
        let reopened = model(binding: {
            await me.wait()
            return Self.profile(42)
        }, tasks: { _ in
            await board.wait()
            throw Self.orbitError(.unreachable)
        })
        reopened.appear()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "the kept list draws before /me or the list answers")
        board.open()
        me.open()
        await reopened.settle()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "an unreachable Orbit keeps the kept rows")
        reopened.disappear()
    }

    func testOneGatewayOutageKeepsTheSnapshot() async {
        await keep([1, 2])
        // A 503 reads as Gateway on `/me` and as Unreachable on the list, and the other way round.
        for (me, board) in [(FfiOrbitErrorReason.gateway, FfiOrbitErrorReason.unreachable), (.unreachable, .gateway)] {
            let outage = model(binding: { throw Self.orbitError(me) }, tasks: { _ in throw Self.orbitError(board) })
            outage.appear()
            await outage.settle()
            XCTAssertEqual(rows(outage, .inProgress), [1, 2], "\(me) on /me and \(board) on the list keep the rows")
            outage.disappear()
        }
        XCTAssertEqual(kept(profile: 42), [1, 2])
    }

    func testCorruptCacheIsDiscarded() async throws {
        await keep([1])
        let files = (FileManager.default.enumerator(at: directory, includingPropertiesForKeys: nil)?
            .compactMap { $0 as? URL } ?? [])
            .filter { $0.lastPathComponent.hasPrefix("tasks-") }
        XCTAssertEqual(files.count, 1)
        try Data("{not json".utf8).write(to: files[0])

        let board = Gate()
        let reopened = model(binding: { Self.profile(42) }, tasks: { _ in
            await board.wait()
            return Self.list([3])
        })
        reopened.appear()
        XCTAssertTrue(isLoading(reopened), "a corrupt file draws nothing")
        XCTAssertFalse(FileManager.default.fileExists(atPath: files[0].path), "and is deleted")
        board.open()
        await reopened.settle()
        XCTAssertEqual(rows(reopened, .inProgress), [3])
        reopened.disappear()
    }

    func testPermanentErrorForgetsTheKeptList() async {
        await keep([1])
        let revoked = model(binding: { Self.profile(42) }, tasks: { _ in throw Self.orbitError(.accessRequired) })
        revoked.appear()
        XCTAssertEqual(rows(revoked, .inProgress), [1])
        await revoked.settle()
        guard case let .failed(notice) = revoked.state else { return XCTFail("revoked access fails") }
        XCTAssertEqual(notice.title, "No access to Orbit")
        XCTAssertNil(kept(profile: 42), "the stale rows are gone from disk too")
        revoked.disappear()
    }

    func testRefusedDetailForgetsTheListAndBackShowsNoStaleRows() async {
        await keep([1])
        let missing = model(binding: { Self.profile(42) }, tasks: Self.offline,
                            detail: { _ in throw Self.orbitError(.notFound) })
        missing.appear()
        await missing.settle()
        missing.disappear()
        _ = try? await missing.detail(for: 1)
        XCTAssertEqual(rows(missing, .inProgress), [1], "a missing task leaves the list")
        XCTAssertEqual(kept(profile: 42), [1])

        let board = Gate()
        let refused = model(binding: { Self.profile(42) }, tasks: { _ in
            await board.wait()
            throw Self.orbitError(.unreachable)
        }, detail: { _ in throw Self.orbitError(.extensionDisabled) })
        refused.appear()
        board.open()
        await refused.settle()
        refused.disappear() // The record opens.
        do {
            _ = try await refused.detail(for: 1)
            XCTFail("the refusal reaches the record")
        } catch {}
        XCTAssertNil(kept(profile: 42), "the refused list is gone from disk")

        let held = Gate()
        let back = model(binding: { Self.profile(42) }, tasks: { _ in
            await held.wait()
            throw Self.orbitError(.unreachable)
        })
        refused.appear() // Back.
        XCTAssertFalse(refused.isLoaded, "Back draws no revoked rows")
        back.appear()
        XCTAssertFalse(back.isLoaded, "nor does the next launch")
        held.open()
        await refused.settle()
        await back.settle()
        refused.disappear()
        back.disappear()
    }

    func testListReadBeforeOrbitNamesTheNewProfileIsKeptOnlyForIt() async {
        await keep([42])

        // Rebound to 43 elsewhere. `/me` answers only after the list read.
        let gate = Gate()
        let rebound = model(binding: {
            await gate.wait()
            return Self.profile(43)
        }, tasks: { _ in Self.list([43]) })
        rebound.appear()
        XCTAssertEqual(rows(rebound, .inProgress), [42], "the last confirmed profile's list draws at once")
        await rebound.refresh()
        XCTAssertEqual(rows(rebound, .inProgress), [43], "the read list draws")
        XCTAssertEqual(kept(profile: 42), [42], "nothing is kept before Orbit names the profile")
        XCTAssertNil(kept(profile: 43))
        gate.open()
        await rebound.settle()

        XCTAssertEqual(kept(profile: 42), [42], "the previous profile's file is untouched")
        XCTAssertEqual(kept(profile: 43), [43], "the read list is kept for the profile Orbit named")
        XCTAssertNil(kept(profile: nil), "unbound is not the same as not yet known")
        XCTAssertNil(kept(gateway: "https://other.invalid", profile: 43), "another Gateway keeps its own lists")
        rebound.disappear()
    }

    func testReentryAfterRebindKeepsEachProfilesFile() async {
        // One model across tab switches: 42 while first on screen, rebound to 43 while away.
        let me = LockedCounter()
        let reads = LockedCounter()
        let gate = Gate()
        let tab = model(binding: {
            if me.increment() == 1 { return Self.profile(42) }
            await gate.wait()
            return Self.profile(43)
        }, tasks: { _ in reads.increment() == 1 ? Self.list([42]) : Self.list([43]) })
        tab.appear()
        await tab.settle()
        XCTAssertEqual(kept(profile: 42), [42])
        tab.disappear()

        tab.appear()
        XCTAssertEqual(rows(tab, .inProgress), [42], "the last confirmed profile's rows stay until Orbit answers")
        await tab.refresh()
        XCTAssertEqual(rows(tab, .inProgress), [43], "43's list, read before /me answers, draws")
        XCTAssertEqual(kept(profile: 42), [42], "and does not overwrite 42's file")
        XCTAssertNil(kept(profile: 43), "nor is kept before Orbit names 43")
        gate.open()
        await tab.settle()
        XCTAssertEqual(kept(profile: 43), [43], "once Orbit names 43 the list is kept for it")
        XCTAssertEqual(kept(profile: 42), [42])
        XCTAssertEqual(rows(tab, .inProgress), [43])
        tab.disappear()
    }

    func testRebindWhileOpenDropsThePreviousProfilesRows() async {
        await keep([42])
        let calls = LockedCounter()
        let open = model(binding: { Self.profile(42) }, boundProfile: Self.bound(43), tasks: { _ in
            calls.increment()
            return Self.list([43])
        })
        await open.resolveBinding()
        XCTAssertEqual(rows(open, .inProgress), [42])
        await open.loadBoundProfile()
        XCTAssertTrue(isLoading(open), "another profile drops the previous profile's rows")
        await open.settle()
        XCTAssertEqual(rows(open, .inProgress), [43])
        XCTAssertEqual(calls.value, 1)
        XCTAssertEqual(kept(profile: 42), [42])
        XCTAssertEqual(kept(profile: 43), [43])
    }

    func testRealtimeBurstReadsOnce() async {
        let calls = LockedCounter()
        let burst = model(tasks: { _ in
            calls.increment()
            return Self.list([1])
        })
        for _ in 0..<10 { burst.invalidate() }
        await burst.settle()
        XCTAssertEqual(calls.value, 1, "a burst of notices reads once")
    }

    func testNoticesDuringPullToRefreshReadOnceMoreNeverAlongside() async {
        let gate = Gate()
        let calls = LockedCounter()
        let active = LockedCounter()
        let overlapped = LockedCounter()
        let busy = model(tasks: { _ in
            if active.increment() > 1 { overlapped.increment() }
            defer { active.decrement() }
            if calls.increment() == 1 { await gate.wait() }
            return Self.list([1])
        })
        let manual = Task { await busy.refresh() }
        while calls.value == 0 { await Task.yield() }
        for _ in 0..<5 {
            busy.invalidate()
            await busy.pendingInvalidation?.value
        }
        XCTAssertEqual(calls.value, 1, "no second read starts while one runs")
        gate.open()
        await manual.value
        await busy.settle()
        XCTAssertEqual(calls.value, 2, "the notices read once more after the pull")
        XCTAssertEqual(overlapped.value, 0, "never two reads at once")
    }

    func testLaneTotalsCountUnlessSearching() async {
        let counts = FfiTaskLaneCounts(backlog: 3, todo: 2, inProgress: 1, done: 120)
        let tasks = model(tasks: { _ in Self.list([1], done: [9], cursor: "p2", counts: counts) })
        await tasks.refresh()
        tasks.lane = .done
        let unfiltered = tasks.view(query: "")
        XCTAssertEqual(unfiltered.lanes.map(\.count), [1, 2, 3, 120])
        XCTAssertEqual(unfiltered.subtitle, "Done · 120")
        XCTAssertEqual(tasks.view(query: "Task 9").lanes.map(\.count), [0, 0, 0, 1])
        XCTAssertEqual(tasks.view(query: "#").lanes.map(\.count), [1, 0, 0, 1], "a typed # counts loaded rows")
    }

    func testLoadMoreAppendsNewDoneRowsAndRefreshRereadsTheLoadedRange() async {
        let cursors = LockedBox<String>([])
        let reads = LockedBox<Int64?>([])
        let finished = LockedCounter()
        let tasks = model(
            tasks: { through in
                reads.append(through)
                // Task 1 was open; it ends after the user loaded every Done page.
                return finished.value == 0
                    ? Self.list([1], done: [5, 4], cursor: "below-4")
                    : Self.list([], done: [5, 4, 3, 2, 1], cursor: nil)
            },
            moreDone: { cursor in
                cursors.append(cursor)
                return FfiPhoneDonePage(
                    tasks: [Self.task(4, .done, .completed), Self.task(3, .done, .completed), Self.task(2, .done, .completed)],
                    nextCursor: nil, laneCounts: nil
                )
            }
        )
        await tasks.refresh()
        XCTAssertEqual(tasks.doneNextCursor, "below-4")
        await tasks.loadMoreDone()
        XCTAssertEqual(cursors.all, ["below-4"])
        XCTAssertEqual(rows(tasks, .done), [5, 4, 3, 2], "a Done task already shown is not repeated")
        XCTAssertNil(tasks.doneNextCursor, "the last page hides Load more")

        finished.increment()
        await tasks.refresh()
        XCTAssertEqual(reads.all, [nil, 2], "the refresh reads Done down to the oldest row shown")
        XCTAssertEqual(rows(tasks, .done), [5, 4, 3, 2, 1], "the task that ended in the loaded range shows")
    }

    func testRefusedPageForgetsTheListAndUnreachablePageKeepsTheRow() async {
        let unreachable = model(tasks: { _ in Self.list([1], done: [9], cursor: "p2") })
        await unreachable.resolveBinding()
        await unreachable.refresh()
        await unreachable.loadMoreDone()
        XCTAssertEqual(unreachable.doneNextCursor, "p2", "an unreachable page keeps Load more")
        XCTAssertEqual(rows(unreachable, .done), [9])

        let refused = model(tasks: { _ in Self.list([1], done: [9], cursor: "p2") },
                            moreDone: { _ in throw Self.orbitError(.extensionDisabled) })
        await refused.resolveBinding()
        await refused.refresh()
        XCTAssertEqual(kept(profile: nil), [1, 9], "the list was kept")
        await refused.loadMoreDone()
        guard case let .failed(notice) = refused.state else { return XCTFail("a refused page fails") }
        XCTAssertEqual(notice.title, "Tasks are turned off in Orbit")
        let reopened = kept(profile: nil)
        XCTAssertNil(reopened, "the refused list is gone from disk")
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
