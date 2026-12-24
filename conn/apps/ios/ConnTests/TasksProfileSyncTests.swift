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

    nonisolated private static func profile(_ id: Int64) -> FfiOrbitBoundProfile {
        FfiOrbitBoundProfile(
            profile: FfiOrbitProfile(id: id, name: "Synthetic", settingsVersion: 1, updatedAt: "2026-12-02T10:00:00Z"),
            settings: FfiOrbitProfileSettings(profileId: id, version: 1, updatedAt: "2026-12-02T10:00:00Z",
                                              workspaces: [], appearance: nil)
        )
    }

    nonisolated private static func orbitError(_ reason: FfiOrbitErrorReason) -> FfiError {
        .Orbit(message: "synthetic", reason: reason)
    }

    private func model(
        gateway: String = "https://gateway.invalid",
        profile: FfiOrbitBoundProfile? = nil,
        tasks: @escaping @Sendable () async throws -> FfiPhoneTasks,
        moreDone: (@Sendable (String) async throws -> FfiPhoneDonePage)? = nil,
        debounce: Duration = .zero
    ) -> TasksModel {
        TasksModel(
            boundProfileLoader: { profile },
            tasksLoader: tasks,
            moreDoneLoader: moreDone ?? { _ in throw Self.orbitError(.unreachable) },
            cacheDirectory: directory,
            gateway: gateway,
            debounce: debounce
        )
    }

    private func rows(_ model: TasksModel, _ lane: FfiTaskLane, query: String = "") -> [Int64] {
        model.lane = lane
        return model.view(query: query).rows.map(\.id)
    }

    private func isLoading(_ model: TasksModel) -> Bool {
        if case .loading = model.state { return true }
        return false
    }

    func testKeptListDrawsAtOnceAndKeepsShowingWhileOffline() async {
        let first = model(tasks: { Self.list([1, 2]) })
        await first.refresh()
        XCTAssertEqual(rows(first, .inProgress), [1, 2])

        let reopened = model(tasks: { throw Self.orbitError(.unreachable) })
        reopened.hydrate()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "the kept list draws before any read")
        await reopened.refresh()
        XCTAssertEqual(rows(reopened, .inProgress), [1, 2], "an unreachable Orbit keeps the kept rows")
        XCTAssertTrue(reopened.isLoaded)
    }

    func testCorruptCacheIsDiscarded() async throws {
        await model(tasks: { Self.list([1]) }).refresh()
        let files = try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
            .filter { $0.lastPathComponent.hasPrefix("tasks-") }
        XCTAssertEqual(files.count, 1)
        try Data("{not json".utf8).write(to: files[0])

        let reopened = model(tasks: { Self.list([3]) })
        reopened.hydrate()
        XCTAssertTrue(isLoading(reopened), "a corrupt file draws nothing")
        XCTAssertFalse(FileManager.default.fileExists(atPath: files[0].path), "and is deleted")
        await reopened.refresh()
        XCTAssertEqual(rows(reopened, .inProgress), [3])
    }

    func testPermanentErrorForgetsTheKeptList() async {
        await model(tasks: { Self.list([1]) }).refresh()
        let revoked = model(tasks: { throw Self.orbitError(.accessRequired) })
        revoked.hydrate()
        XCTAssertEqual(rows(revoked, .inProgress), [1])
        await revoked.refresh()
        guard case let .failed(notice) = revoked.state else { return XCTFail("revoked access fails") }
        XCTAssertEqual(notice.title, "No access to Orbit")

        let reopened = model(tasks: { Self.list([2]) })
        reopened.hydrate()
        XCTAssertTrue(isLoading(reopened), "the stale rows are gone from disk too")
    }

    func testKeptListBelongsToOneProfileAndGateway() async {
        let bound = model(profile: Self.profile(42), tasks: { Self.list([42]) })
        await bound.loadBoundProfile()
        await bound.refresh()

        let calls = LockedCounter()
        let other = model(profile: Self.profile(43), tasks: {
            calls.increment()
            return Self.list([43])
        })
        other.hydrate()
        XCTAssertEqual(rows(other, .inProgress), [42], "the last profile's list draws until Orbit names one")
        await other.loadBoundProfile()
        XCTAssertTrue(isLoading(other), "another profile drops the previous profile's rows")
        await other.settle()
        XCTAssertEqual(rows(other, .inProgress), [43])
        XCTAssertEqual(calls.value, 1)

        let reopened = model(profile: Self.profile(43), tasks: { throw Self.orbitError(.unreachable) })
        reopened.hydrate()
        XCTAssertEqual(rows(reopened, .inProgress), [43])

        let otherGateway = model(gateway: "https://other.invalid", tasks: { Self.list([7]) })
        otherGateway.hydrate()
        XCTAssertTrue(isLoading(otherGateway), "another Gateway keeps its own list")
    }

    func testRealtimeBurstReadsOnceAndInFlightReadsOnceMore() async {
        let calls = LockedCounter()
        let burst = model(tasks: {
            calls.increment()
            return Self.list([1])
        })
        for _ in 0..<10 { burst.invalidate() }
        await burst.settle()
        XCTAssertEqual(calls.value, 1, "a burst of notices reads once")

        let gate = Gate()
        let inFlightCalls = LockedCounter()
        let busy = model(tasks: {
            if inFlightCalls.increment() == 1 { await gate.wait() }
            return Self.list([1])
        })
        busy.read()
        while inFlightCalls.value == 0 { await Task.yield() }
        for _ in 0..<5 { busy.read() }
        gate.open()
        await busy.settle()
        XCTAssertEqual(inFlightCalls.value, 2, "notices during a read cause one more read, not five")
    }

    func testLaneTotalsCountUnlessSearching() async {
        let counts = FfiTaskLaneCounts(backlog: 3, todo: 2, inProgress: 1, done: 120)
        let tasks = model(tasks: { Self.list([1], done: [9], cursor: "p2", counts: counts) })
        await tasks.refresh()
        tasks.lane = .done
        let unfiltered = tasks.view(query: "")
        XCTAssertEqual(unfiltered.lanes.map(\.count), [1, 2, 3, 120])
        XCTAssertEqual(unfiltered.subtitle, "Done · 120")
        XCTAssertEqual(tasks.view(query: "Task 9").lanes.map(\.count), [0, 0, 0, 1])
    }

    func testLoadMoreAppendsNewDoneRowsAndAdvancesTheCursor() async {
        let cursors = LockedBox<String>([])
        let tasks = model(
            tasks: { Self.list([1], done: [9], cursor: "p2") },
            moreDone: { cursor in
                cursors.append(cursor)
                return FfiPhoneDonePage(
                    tasks: [Self.task(9, .done, .completed), Self.task(8, .done, .completed)],
                    nextCursor: nil, laneCounts: nil
                )
            }
        )
        await tasks.refresh()
        XCTAssertEqual(tasks.doneNextCursor, "p2")
        await tasks.loadMoreDone()
        XCTAssertEqual(cursors.all, ["p2"])
        XCTAssertEqual(rows(tasks, .done), [9, 8], "a Done task already shown is not repeated")
        XCTAssertNil(tasks.doneNextCursor, "the last page hides Load more")

        await tasks.refresh()
        XCTAssertEqual(rows(tasks, .done), [9, 8], "a refresh keeps the older pages")
        XCTAssertNil(tasks.doneNextCursor)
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
