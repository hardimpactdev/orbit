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
        debounce: Duration = .zero
    ) -> TasksModel {
        TasksModel(
            bindingLoader: binding,
            boundProfileLoader: { boundProfile },
            tasksLoader: tasks,
            moreDoneLoader: moreDone,
            cacheDirectory: directory,
            gateway: gateway,
            debounce: debounce
        )
    }

    /// What a reopened tab bound to `profile` draws from disk before any list read.
    private func kept(gateway: String = "https://gateway.invalid", profile: Int64?) async -> [Int64]? {
        let reopened = model(gateway: gateway, binding: { profile.map(Self.profile) }, tasks: Self.offline)
        await reopened.resolveBinding()
        guard reopened.isLoaded else { return nil }
        return reopened.view(query: "").rows.map(\.id) + rows(reopened, .done)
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

    func testKeptListDrawsOnceOrbitConfirmsTheProfileAndSurvivesOffline() async {
        let first = model(binding: { Self.profile(42) }, tasks: { _ in Self.list([1, 2]) })
        await first.resolveBinding()
        await first.refresh()
        XCTAssertEqual(rows(first, .inProgress), [1, 2])

        let reopened = model(binding: { Self.profile(42) }, tasks: Self.offline)
        await reopened.resolveBinding()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "the kept list draws before any list read")
        await reopened.refresh()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "an unreachable Orbit keeps the kept rows")

        let offline = model(binding: { throw Self.orbitError(.unreachable) }, tasks: Self.offline)
        await offline.resolveBinding()
        XCTAssertEqual(rows(offline, .inProgress), [1, 2], "offline, the last confirmed profile's list draws")
    }

    func testCorruptCacheIsDiscarded() async throws {
        let first = model(tasks: { _ in Self.list([1]) })
        await first.resolveBinding()
        await first.refresh()
        let files = (FileManager.default.enumerator(at: directory, includingPropertiesForKeys: nil)?
            .compactMap { $0 as? URL } ?? [])
            .filter { $0.lastPathComponent.hasPrefix("tasks-") }
        XCTAssertEqual(files.count, 1)
        try Data("{not json".utf8).write(to: files[0])

        let reopened = model(tasks: { _ in Self.list([3]) })
        await reopened.resolveBinding()
        XCTAssertTrue(isLoading(reopened), "a corrupt file draws nothing")
        XCTAssertFalse(FileManager.default.fileExists(atPath: files[0].path), "and is deleted")
        await reopened.refresh()
        XCTAssertEqual(rows(reopened, .inProgress), [3])
    }

    func testPermanentErrorForgetsTheKeptList() async {
        let first = model(tasks: { _ in Self.list([1]) })
        await first.resolveBinding()
        await first.refresh()
        let revoked = model(tasks: { _ in throw Self.orbitError(.accessRequired) })
        await revoked.resolveBinding()
        XCTAssertEqual(rows(revoked, .inProgress), [1])
        await revoked.refresh()
        guard case let .failed(notice) = revoked.state else { return XCTFail("revoked access fails") }
        XCTAssertEqual(notice.title, "No access to Orbit")
        let reopened = await kept(profile: nil)
        XCTAssertNil(reopened, "the stale rows are gone from disk too")
    }

    func testListReadBeforeOrbitNamesTheNewProfileIsKeptOnlyForIt() async {
        let first = model(binding: { Self.profile(42) }, tasks: { _ in Self.list([42]) })
        await first.resolveBinding()
        await first.refresh()

        // Rebound to 43 elsewhere. `/me` answers only after the list read.
        let gate = Gate()
        let rebound = model(binding: {
            await gate.wait()
            return Self.profile(43)
        }, tasks: { _ in Self.list([43]) })
        let resolving = Task { await rebound.resolveBinding() }
        await rebound.refresh()
        XCTAssertEqual(rows(rebound, .inProgress), [43], "the read list draws")
        let before = await kept(profile: 42)
        XCTAssertEqual(before, [42], "nothing is kept before Orbit names the profile")
        gate.open()
        await resolving.value

        let keptFor42 = await kept(profile: 42)
        XCTAssertEqual(keptFor42, [42], "the previous profile's file is untouched")
        let keptFor43 = await kept(profile: 43)
        XCTAssertEqual(keptFor43, [43], "the read list is kept for the profile Orbit named")
        let unbound = await kept(profile: nil)
        XCTAssertNil(unbound, "unbound is not the same as not yet known")
        let otherGateway = await kept(gateway: "https://other.invalid", profile: 43)
        XCTAssertNil(otherGateway, "another Gateway keeps its own lists")
    }

    func testRebindWhileOpenDropsThePreviousProfilesRows() async {
        let first = model(binding: { Self.profile(42) }, tasks: { _ in Self.list([42]) })
        await first.resolveBinding()
        await first.refresh()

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
        let keptFor42 = await kept(profile: 42)
        XCTAssertEqual(keptFor42, [42])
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
        await refused.loadMoreDone()
        guard case let .failed(notice) = refused.state else { return XCTFail("a refused page fails") }
        XCTAssertEqual(notice.title, "Tasks are turned off in Orbit")
        let reopened = await kept(profile: nil)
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
