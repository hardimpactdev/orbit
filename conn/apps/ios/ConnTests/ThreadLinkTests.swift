import UIKit
import XCTest
@testable import Conn

final class ThreadLinkTests: XCTestCase {
    func testOrbitThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "orbit://thread/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testConnThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "conn://thread/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testAgentThreadURLParses() throws {
        let link = try XCTUnwrap(ThreadLink(url: URL(string: "t3-thread://v2/env-1/thread-2")!))
        XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2"))
    }

    func testOtherURLsAreRefused() {
        for text in ["conn://thread/env-1", "conn://thread/env-1/thread-2/extra", "conn://other/env-1/thread-2",
                     "https://thread/env-1/thread-2", "t3-thread://v1/env-1/thread-2", "conn://thread//thread-2",
                     "orbit://thread/env-1", "orbit://thread/env-1/thread-2/extra", "orbit://other/env-1/thread-2",
                     "orbit://thread//thread-2", "orbit-dev://thread/env-1/thread-2"] {
            XCTAssertNil(ThreadLink(url: URL(string: text)!), text)
        }
    }

    func testTaskAgentIdentityRidesInTheQueryOfEveryScheme() throws {
        for text in ["orbit://thread/env-1/thread-2?taskId=42&agentId=7&attemptId=3",
                     "conn://thread/env-1/thread-2?task_id=42&agent_id=7&attempt_id=3",
                     "t3-thread://v2/env-1/thread-2?taskId=42&agent_id=7&attemptId=3"] {
            let link = try XCTUnwrap(ThreadLink(url: URL(string: text)!), text)
            XCTAssertEqual(link, ThreadLink(environmentId: "env-1", threadId: "thread-2", taskId: 42, agentId: 7, attemptId: 3), text)
            XCTAssertEqual(link.target, FfiAgentLinkTarget(taskId: 42, agentId: 7, attemptId: 3, environmentId: "env-1", threadId: "thread-2"))
        }
        let task = try XCTUnwrap(ThreadLink(url: URL(string: "orbit://thread/env-1/thread-2?taskId=42")!))
        XCTAssertEqual(task.taskId, 42)
        XCTAssertNil(task.agentId)
        // A bare link names no task: the resolver classifies it `NotTaskAgent`, never asking Hub.
        let bare = try XCTUnwrap(ThreadLink(url: URL(string: "orbit://thread/env-1/thread-2")!))
        XCTAssertNil(bare.target.taskId)
        XCTAssertEqual(bare.target.environmentId, "env-1")
        XCTAssertEqual(bare.target.threadId, "thread-2")
    }

    /// A link whose task identity is unreadable is refused, never opened as a bare thread link
    /// that would skip Hub.
    func testUnreadableTaskIdentityIsRefused() {
        for text in ["orbit://thread/env-1/thread-2?taskId=0", "orbit://thread/env-1/thread-2?taskId=-4",
                     "orbit://thread/env-1/thread-2?taskId=abc", "orbit://thread/env-1/thread-2?taskId=",
                     "orbit://thread/env-1/thread-2?taskId", "orbit://thread/env-1/thread-2?taskId=1&task_id=2",
                     "orbit://thread/env-1/thread-2?taskId=1&agentId=x", "conn://thread/env-1/thread-2?attempt_id=1.5"] {
            XCTAssertNil(ThreadLink(url: URL(string: text)!), text)
        }
    }

    // MARK: Hub-first resolution (CoreStore.open)

    @MainActor
    private func makeStore(_ resolve: @escaping @MainActor (FfiAgentLinkTarget) async throws -> FfiAgentLinkDisposition) -> CoreStore {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        store.resolveAgentLink = resolve
        return store
    }

    @MainActor
    private func settle(_ store: CoreStore) async {
        for _ in 0..<200 where store.resolvingLink != nil {
            try? await Task.sleep(for: .milliseconds(10))
        }
        await Task.yield()
    }

    private static let taskLink = ThreadLink(environmentId: "env-1", threadId: "thread-2", taskId: 42, agentId: 7)

    private static func history(_ state: FfiAgentLinkHistoryState, reason: FfiAgentLinkHistoryReason = .asleep) -> FfiAgentLinkDisposition {
        .history(history: FfiAgentLinkHistory(taskId: 42, reason: reason, agentId: 7, attemptId: 3, conversation: nil,
                                              state: state, detail: state == .incomplete ? "export cut short" : nil))
    }

    /// A bare link opens as before, after the resolver classified it, without a task.
    @MainActor
    func testBareLinkOpensAsAnOrdinaryThreadLink() async {
        let asked = Calls()
        let store = makeStore { target in asked.targets.append(target); return .notTaskAgent }
        let link = ThreadLink(environmentId: "env-1", threadId: "thread-2")
        store.open(link)
        XCTAssertNil(store.pendingLink, "nothing is pending before the resolver answers")
        await settle(store)
        XCTAssertEqual(asked.targets.map(\.taskId), [nil])
        XCTAssertEqual(store.pendingLink, link)
        XCTAssertEqual(store.consumePendingLink(), PendingThreadLink(link: link, push: false))
        XCTAssertNil(store.pendingLink)
        XCTAssertNil(store.agentLinkNotice)
    }

    /// Live opens the conversation Hub confirmed, on Hub's environment.
    @MainActor
    func testLiveOpensTheConversationHubConfirmed() async {
        let store = makeStore { _ in
            .live(link: FfiLiveAgentLink(taskId: 42, agentId: 7, role: .implementer, environmentId: "env-hub", threadId: "thread-hub"))
        }
        store.open(Self.taskLink, push: true)
        await settle(store)
        XCTAssertEqual(store.pendingThreadLink?.link.environmentId, "env-hub")
        XCTAssertEqual(store.pendingThreadLink?.link.threadId, "thread-hub")
        XCTAssertEqual(store.pendingThreadLink?.push, true, "Back returns where the link was opened")
        XCTAssertNil(store.agentLinkNotice)
    }

    /// History opens no thread and no Station: the notice sends the user to the hosted Tasks
    /// history with Hub's state.
    @MainActor
    func testHistoryOpensNoThreadAndNamesItsState() async {
        let expected: [(FfiAgentLinkHistoryState, String)] = [
            (.available, "history is kept"), (.incomplete, "export cut short"),
            (.unavailable, "No history was kept"), (.archived, "archived"),
        ]
        for (state, words) in expected {
            let store = makeStore { _ in Self.history(state) }
            store.open(Self.taskLink, push: true)
            await settle(store)
            XCTAssertNil(store.pendingLink, "\(state): no thread opens")
            XCTAssertTrue(store.linked.isEmpty, "\(state): no linked store, so nothing connects or wakes")
            XCTAssertEqual(store.agentLinkNotice?.kind, .history(state))
            XCTAssertEqual(store.agentLinkNotice?.push, true)
            XCTAssertNil(store.agentLinkNotice?.retry)
            XCTAssertTrue(store.agentLinkNotice?.message.contains(words) == true, "\(state): \(store.agentLinkNotice?.message ?? "")")
        }
    }

    /// Revoked clears what the link showed and refuses in Hub's words.
    @MainActor
    func testRevokedClearsThePendingLinkAndRefuses() async {
        let answers = Calls()
        answers.answers = [
            .notTaskAgent,
            .revoked(revocation: FfiAgentLinkRevocation(taskId: 42, reason: .accessRequired, message: "Access was revoked.")),
        ]
        let store = makeStore { _ in answers.answers.removeFirst() }
        store.open(ThreadLink(environmentId: "env-1", threadId: "thread-0"))
        await settle(store)
        XCTAssertNotNil(store.pendingLink)
        store.open(Self.taskLink)
        await settle(store)
        XCTAssertNil(store.pendingLink, "the refused link clears pending navigation")
        XCTAssertTrue(store.linked.isEmpty)
        XCTAssertEqual(store.agentLinkNotice?.kind, .revoked)
        XCTAssertEqual(store.agentLinkNotice?.message, "Access was revoked.")
        XCTAssertNil(store.agentLinkNotice?.retry, "a refusal is not retried")
    }

    /// A transport error is retryable, never a refusal and never a cached or woken fallback.
    @MainActor
    func testTransportErrorIsRetryableAndOpensNothing() async throws {
        let calls = Calls()
        let store = makeStore { _ in
            calls.count += 1
            if calls.count == 1 { throw FfiAgentLinkError.Transport(message: "Orbit did not answer.") }
            return .live(link: FfiLiveAgentLink(taskId: 42, agentId: 7, role: nil, environmentId: "env-1", threadId: "thread-2"))
        }
        store.open(Self.taskLink, push: true)
        await settle(store)
        XCTAssertNil(store.pendingLink)
        XCTAssertTrue(store.linked.isEmpty)
        let notice = try XCTUnwrap(store.agentLinkNotice)
        XCTAssertEqual(notice.kind, .retryable)
        XCTAssertEqual(notice.message, "Orbit did not answer.")
        XCTAssertEqual(notice.retry, PendingThreadLink(link: Self.taskLink, push: true))
        store.retryAgentLink(notice)
        await settle(store)
        XCTAssertEqual(calls.count, 2, "Try again asks Hub again")
        XCTAssertEqual(store.pendingLink?.threadId, "thread-2")
        XCTAssertNil(store.agentLinkNotice)
    }

    /// Hub's other errors end the link without a retry.
    @MainActor
    func testNotFoundEndsTheLink() async {
        let store = makeStore { _ in throw FfiAgentLinkError.NotFound(message: "Orbit doesn't know task 42.") }
        store.open(Self.taskLink)
        await settle(store)
        XCTAssertNil(store.pendingLink)
        XCTAssertEqual(store.agentLinkNotice?.kind, .failed)
        XCTAssertNil(store.agentLinkNotice?.retry)
    }

    /// A newer link wins: an older answer arriving later is dropped.
    @MainActor
    func testNewerLinkSupersedesAnOlderResolution() async {
        let gate = ResolutionGate()
        let store = makeStore { target in
            if target.taskId == 42 {
                await gate.wait()
                return .live(link: FfiLiveAgentLink(taskId: 42, agentId: 7, role: nil, environmentId: "env-old", threadId: "thread-old"))
            }
            return .notTaskAgent
        }
        store.open(Self.taskLink)
        let newer = ThreadLink(environmentId: "env-1", threadId: "thread-new")
        store.open(newer)
        await settle(store)
        XCTAssertEqual(store.pendingLink, newer)
        gate.open()
        try? await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(store.pendingLink, newer, "the superseded Live answer opens nothing")
        XCTAssertTrue(store.linked.isEmpty)
    }

    /// Signing out drops a link still being resolved.
    @MainActor
    func testSignOutDropsALinkBeingResolved() async {
        let gate = ResolutionGate()
        let store = makeStore { _ in await gate.wait(); return Self.history(.available) }
        store.open(Self.taskLink)
        XCTAssertNotNil(store.resolvingLink)
        store.disconnect()
        XCTAssertNil(store.resolvingLink)
        gate.open()
        try? await Task.sleep(for: .milliseconds(50))
        XCTAssertNil(store.pendingLink)
        XCTAssertNil(store.agentLinkNotice, "the old account's answer shows nothing")
    }

    // MARK: A Tasks panel openTaskAgent (5C-6)

    /// The handoff the Tasks panel sends for an agent of task 42.
    private static let handoff = TaskAgentHandoff(environmentId: "env-panel", threadId: "thread-panel", taskId: 42,
                                                  agentLabel: "Implementer")

    /// Every live interactive state (`asking`, `awaiting_approval`, `errored`) is `Live` to Hub:
    /// the chat opens pushed above the panel on the environment and thread Hub confirmed, never
    /// the panel's, and only after Hub answered.
    @MainActor
    func testLiveTaskAgentFromThePanelOpensHubsConversationPushed() async {
        for state in ["asking", "awaiting_approval", "errored"] {
            let asked = Calls()
            let store = makeStore { target in
                asked.targets.append(target)
                return .live(link: FfiLiveAgentLink(taskId: 42, agentId: 7, role: .implementer,
                                                    environmentId: "env-hub-\(state)", threadId: "thread-hub-\(state)"))
            }
            store.open(Self.handoff.link, push: true)
            XCTAssertNil(store.pendingLink, "\(state): nothing opens before Hub answers")
            XCTAssertTrue(store.linked.isEmpty, "\(state): nothing connects before Hub answers")
            await settle(store)
            XCTAssertEqual(asked.targets, [FfiAgentLinkTarget(taskId: 42, agentId: nil, attemptId: nil,
                                                              environmentId: "env-panel", threadId: "thread-panel")])
            let pending = store.consumePendingLink()
            XCTAssertEqual(pending?.link.environmentId, "env-hub-\(state)")
            XCTAssertEqual(pending?.link.threadId, "thread-hub-\(state)")
            XCTAssertEqual(pending?.link.taskId, 42)
            XCTAssertEqual(pending?.link.agentId, 7)
            XCTAssertEqual(pending?.push, true, "\(state): Back returns to the Tasks panel")
            XCTAssertNil(store.agentLinkNotice)
        }
    }

    /// A sleeping or deleted task's agent opens its retained history: no thread, no linked store,
    /// so zero wakes and zero Station contact.
    @MainActor
    func testSleepingOrDeletedTaskAgentFromThePanelWakesNothing() async {
        for reason in [FfiAgentLinkHistoryReason.asleep, .gone, .notReady, .staleEnvironment, .noConversation, .notStarted] {
            let store = makeStore { _ in Self.history(.available, reason: reason) }
            store.open(Self.handoff.link, push: true)
            await settle(store)
            XCTAssertNil(store.pendingLink, "\(reason): no thread opens")
            XCTAssertTrue(store.linked.isEmpty, "\(reason): nothing connects or wakes")
            XCTAssertEqual(store.agentLinkNotice?.kind, .history(.available))
            XCTAssertEqual(store.agentLinkNotice?.push, true, "\(reason): history opens above the panel")
        }
    }

    /// A revoked agent link from the panel fails closed: what was pending is cleared, nothing
    /// connects, and Try again is not offered.
    @MainActor
    func testRevokedTaskAgentFromThePanelFailsClosed() async {
        let answers = Calls()
        answers.answers = [
            .live(link: FfiLiveAgentLink(taskId: 42, agentId: 7, role: nil, environmentId: "env-hub", threadId: "thread-hub")),
            .revoked(revocation: FfiAgentLinkRevocation(taskId: 42, reason: .accessRequired, message: "Access was revoked.")),
        ]
        let store = makeStore { _ in answers.answers.removeFirst() }
        store.open(Self.handoff.link, push: true)
        await settle(store)
        XCTAssertNotNil(store.pendingLink)
        store.open(Self.handoff.link, push: true)
        await settle(store)
        XCTAssertNil(store.pendingLink, "the refusal clears the earlier live conversation")
        XCTAssertTrue(store.linked.isEmpty)
        XCTAssertEqual(store.agentLinkNotice?.kind, .revoked)
        XCTAssertNil(store.agentLinkNotice?.retry)
    }

    /// `CoreStore.answer` hands `TaskAgentChat` exactly what Hub said.
    @MainActor
    func testHubAnswersMapOntoTheSharedDecision() {
        let live = FfiAgentLinkDisposition.live(link: FfiLiveAgentLink(taskId: 42, agentId: nil, role: nil,
                                                                       environmentId: "env-hub", threadId: "thread-hub"))
        XCTAssertEqual(CoreStore.answer(live), .live(environmentId: "env-hub", threadId: "thread-hub", taskId: 42, agentId: nil))
        XCTAssertEqual(CoreStore.answer(.notTaskAgent), .notTaskAgent)
        XCTAssertEqual(CoreStore.answer(Self.history(.archived)), .history)
        XCTAssertEqual(CoreStore.answer(.revoked(revocation: FfiAgentLinkRevocation(taskId: 42, reason: .accessRequired, message: ""))),
                       .revoked)
        XCTAssertFalse(TaskAgentChat.route(CoreStore.answer(Self.history(.available)),
                                           for: PendingThreadLink(link: Self.taskLink, push: true)).contactsStation)
    }

    /// History opens the hosted Tasks panel: above the screen it was opened from, or as the tab.
    @MainActor
    func testHistoryOpensTheHostedTasksPanel() {
        let tasks = WorkspaceRoute.panel(PanelsModel.tasksPanelId)
        let thread = WorkspaceRoute.thread("t", scope: "")
        XCTAssertTrue(WorkspaceRootView.historyDestination(push: false, tab: .threads, path: [thread]) == (.tasks, []))
        XCTAssertTrue(WorkspaceRootView.historyDestination(push: true, tab: .tasks, path: []) == (.tasks, []),
                      "from the Tasks tab it stays on the board")
        XCTAssertTrue(WorkspaceRootView.historyDestination(push: true, tab: .threads, path: [thread]) == (.threads, [thread, tasks]),
                      "from a thread, Back returns to it")
        XCTAssertTrue(WorkspaceRootView.historyDestination(push: true, tab: .panels, path: [tasks]) == (.panels, [tasks]),
                      "from the pushed panel it stays put")
    }
}

/// What a test resolver was asked and answers.
@MainActor
private final class Calls {
    var targets: [FfiAgentLinkTarget] = []
    var answers: [FfiAgentLinkDisposition] = []
    var count = 0
}

/// Holds a resolution until the test opens it.
@MainActor
private final class ResolutionGate {
    private var waiters: [CheckedContinuation<Void, Never>] = []
    private var isOpen = false

    func wait() async {
        guard !isOpen else { return }
        await withCheckedContinuation { waiters.append($0) }
    }

    func open() {
        isOpen = true
        waiters.forEach { $0.resume() }
        waiters = []
    }
}

/// Conn has no push registration: launch and sign-out reach neither APNs nor
/// a Hub push route.
final class NoRemotePushTests: XCTestCase {
    override func setUp() {
        super.setUp()
        PushRouteRecorder.reset()
        URLProtocol.registerClass(PushRouteRecorder.self)
    }

    override func tearDown() {
        URLProtocol.unregisterClass(PushRouteRecorder.self)
        super.tearDown()
    }

    @MainActor
    func testLaunchDoesNotRegisterForRemoteNotifications() {
        XCTAssertFalse(UIApplication.shared.isRegisteredForRemoteNotifications)
    }

    @MainActor
    func testSignOutCallsNoPushRoute() async throws {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        store.disconnect()
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertEqual(PushRouteRecorder.requests, [])
    }
}

/// Records, and fails, any request to a push route.
private final class PushRouteRecorder: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var recorded: [String] = []

    static var requests: [String] { lock.withLock { recorded } }
    static func reset() { lock.withLock { recorded = [] } }

    override class func canInit(with request: URLRequest) -> Bool {
        let path = request.url?.path() ?? ""
        guard path.contains("/conn/me/push") || path.hasSuffix("/conn/me") else { return false }
        lock.withLock { recorded.append("\(request.httpMethod ?? "GET") \(path)") }
        return true
    }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        client?.urlProtocol(self, didFailWithError: URLError(.cancelled))
    }

    override func stopLoading() {}
}
