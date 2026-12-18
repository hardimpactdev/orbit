import XCTest
@testable import Conn

final class InboxAttentionTests: XCTestCase {
    /// The roll-up reads every machine's session, so a machine that drops or reconnects must
    /// recompute it even when no shell publishes.
    @MainActor
    func testSessionChangeRecomputesAttentionWithoutAShellPublish() async {
        let publications = InboxPublications()
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true, publications: publications)
        let committed = expectation(description: "attention recomputed")
        publications.onCommit = { committed.fulfill() }
        store.handleState(FfiSessionState(revision: 1, connectionId: 1, phase: .idle(message: nil),
                                          serverUrl: nil, environmentId: "b", offlineReady: false,
                                          showsOffline: false, hasConnected: true, identityEpoch: 1,
                                          failedTries: 0, startRetries: 0, inGrace: false))
        await fulfillment(of: [committed], timeout: 5)
    }

    /// An Orbit Instance connected on demand for a remote subagent stays out of `inboxOwners` so
    /// the thread list is never bloated, while remaining in `allOwners` for attention roll-up.
    @MainActor
    func testOnDemandInstanceIsExcludedFromInboxOwnersButIncludedInAllOwners() {
        let root = CoreStore(scope: "root-" + UUID().uuidString, deferOrbit: true)
        let hostNode = CoreStore(scope: "node-" + UUID().uuidString, deferOrbit: true)
        hostNode.isOrbitInstance = false
        let onDemandInstance = CoreStore(scope: "inst-" + UUID().uuidString, deferOrbit: true)
        onDemandInstance.isOrbitInstance = true

        root.registerLinked(hostNode)
        root.registerLinked(onDemandInstance)

        XCTAssertFalse(hostNode.isUnlistedInstance)
        XCTAssertTrue(onDemandInstance.isUnlistedInstance)
        XCTAssertEqual(root.inboxOwners.map(\.scope), [root.scope, hostNode.scope])
        XCTAssertEqual(root.allOwners.map(\.scope), [root.scope, hostNode.scope, onDemandInstance.scope])
    }
}

/// The open thread on iPhone draws the goal, activity, request and unread the core supplies
/// (conn-state's `OpenThreadState`, replayed in conn-ffi from
/// `crates/conn-state/tests/fixtures/open_thread_transitions.json`), beside the inbox row's
/// badge for the same step. These run in `ConnTests`, never skipped.
extension InboxAttentionTests {
    private static let thread = "t-open"
    private static let objective = "Make every open-thread test pass"

    private func goal(_ status: FfiOpenGoalStatus, objective: String = objective) -> FfiOpenGoal {
        FfiOpenGoal(objective: objective, status: status, checks: nil, tokensUsed: 12_400,
                    tokenBudget: nil, timeUsedSeconds: 95)
    }

    private func question(_ entry: String, request: String) -> FfiPendingQuestion {
        FfiPendingQuestion(entryId: entry, requestId: request, questions: [], contextMarkdown: nil,
                           contextPreview: nil, answerable: true, dismissible: true)
    }

    private func snapshot(_ state: FfiOpenThreadState, question: FfiPendingQuestion? = nil,
                          synchronized: Bool = true, thread: String = thread) -> FfiThreadSnapshot {
        FfiThreadSnapshot(
            hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false,
            historyRequestId: nil, historyFailed: false, threadId: thread, projectId: "p-open",
            title: "Open thread replay", branch: nil, modelLabel: nil, entries: [], outbox: [],
            feedDetails: [:], delegatedTaskIds: [:], workGroups: [], working: state.activity == .working,
            activeRunId: nil, queuedCount: 0, synchronized: synchronized, pendingApprovals: [],
            pendingQuestion: question, activeWorkStartedAtMs: nil, serverClockOffsetMs: 0,
            turnAgents: nil, queueRows: [], openState: state)
    }

    private func row(_ status: FfiRowStatus?) -> FfiThreadSummary {
        FfiThreadSummary(
            orderGroup: 0, orderKey: "a", orderTimeMs: 0, sidebarProjectKey: "p-open", orbitProjectSlug: nil,
            id: Self.thread, projectId: "p-open", title: "Open thread replay", branch: nil, activity: .idle,
            updatedAt: nil, settled: false, pinned: false, unread: false, failureMessage: nil,
            usageLimited: false, provider: nil, model: nil, effort: nil, rowStatus: status, agents: [])
    }

    private func state(_ goal: FfiOpenGoal?, _ activity: FfiOpenActivity, request: FfiOpenRequest? = nil,
                       unread: Bool = false, stale: [String] = []) -> FfiOpenThreadState {
        FfiOpenThreadState(goal: goal, activity: activity, pendingRequest: request, unread: unread,
                           staleRequestEntryIds: stale)
    }

    /// One step: the core's snapshot reaches the open thread on connection `connection`, and the
    /// strip, the composer's question and the inbox badge read what it supplied.
    @MainActor
    private func apply(_ store: CoreStore, _ snapshot: FfiThreadSnapshot, connection: UInt64 = 1,
                       interactive: Bool = true, row status: FfiRowStatus?,
                       file: StaticString = #filePath, line: UInt = #line)
        -> (OpenThreadPresentation, FfiPendingQuestion?, RowBadge?) {
        store.acceptThread(snapshot, connectionId: connection)
        XCTAssertEqual(store.openThread, snapshot, "the open thread takes the core's snapshot", file: file, line: line)
        let offered = ThreadView.offeredRequests(open: store.openThread, shown: store.openThread, interactive: interactive)
        return (OpenThreadPresentation(snapshot.openState), offered.question,
                InboxView.badge(row(status), rolledUp: false))
    }

    @MainActor
    func testOpenThreadDrawsTheCoresGoalActivityQuestionUnreadAndRecovery() {
        let store = CoreStore(scope: "open-" + UUID().uuidString, deferOrbit: true)
        store.openThread(Self.thread)

        // Cold start: a run checks the goal.
        var (strip, offered, badge) = apply(store, snapshot(state(goal(.checking), .working)), row: .goalChecking)
        XCTAssertEqual(strip.goal?.objective, Self.objective)
        XCTAssertEqual(strip.goal?.status, .checking)
        XCTAssertEqual(OpenThreadPresentation.label(.checking), "Checking")
        XCTAssertEqual(strip.goal?.usage, "12.4k tokens · 1m 35s")
        XCTAssertEqual(strip.activityLabel, "Working")
        XCTAssertTrue(strip.isVisible)
        XCTAssertNil(offered)
        XCTAssertEqual(badge, .row(.goalChecking))

        // Shell only: the shell asks before the timeline has the card; no panel, a label.
        let shellAsks = FfiOpenRequest(kind: .question, child: false, requestId: "req-q1", entryId: nil, actionable: false)
        (strip, offered, badge) = apply(store, snapshot(state(goal(.checking), .working, request: shellAsks)), row: .question)
        XCTAssertEqual(strip.requestLabel, "Waiting on your answer")
        XCTAssertNil(offered, "nothing to answer until the timeline has the card")
        XCTAssertEqual(badge, .row(.question))

        // The question reaches the timeline: the composer offers it.
        let q1 = question("item-q1", request: "req-q1")
        let asks = FfiOpenRequest(kind: .question, child: false, requestId: "req-q1", entryId: "item-q1", actionable: true)
        (strip, offered, badge) = apply(store, snapshot(state(goal(.checking), .working, request: asks), question: q1),
                                        row: .question)
        XCTAssertEqual(offered, q1)
        XCTAssertNil(strip.requestLabel, "the composer's card shows it")

        // Disconnect: only the activity changes; nothing is answerable offline.
        (strip, offered, _) = apply(store, snapshot(state(goal(.checking), .disconnected, request: asks), question: q1),
                                    interactive: false, row: .question)
        XCTAssertEqual(strip.activityLabel, "Disconnected")
        XCTAssertEqual(strip.goal?.objective, Self.objective)
        XCTAssertEqual(strip.goal?.status, .checking)
        XCTAssertNil(offered)

        // Recovery on a new connection, shell first: the timeline still shows the answered
        // question, which the core lists as stale; it is not offered.
        (strip, offered, badge) = apply(store, snapshot(state(goal(.checking), .working, stale: ["item-q1"]),
                                                        question: q1, synchronized: false),
                                        connection: 2, row: .goalChecking)
        XCTAssertNil(offered, "a stale card is not offered")
        XCTAssertNil(strip.requestLabel)
        XCTAssertEqual(strip.activityLabel, "Working")
        XCTAssertEqual(badge, .row(.goalChecking))

        // The timeline catches up with a newer question: offered again.
        let q2 = question("item-q2", request: "req-q2")
        let asksAgain = FfiOpenRequest(kind: .question, child: false, requestId: "req-q2", entryId: "item-q2", actionable: true)
        (_, offered, _) = apply(store, snapshot(state(goal(.checking), .working, request: asksAgain), question: q2),
                                connection: 2, row: .goalChecking)
        XCTAssertEqual(offered, q2)

        // The goal is met, unseen: the row shows Goal met.
        (strip, offered, badge) = apply(store, snapshot(state(goal(.complete), .idle, unread: true)),
                                        connection: 2, row: .goalMet)
        XCTAssertEqual(strip.goal?.status, .complete)
        XCTAssertTrue(strip.unread)
        XCTAssertNil(strip.activityLabel)
        XCTAssertEqual(OpenThreadPresentation.label(.complete), "Complete")
        XCTAssertEqual(badge, .row(.goalMet))

        // Seen (a shell-only visit): unread and the row's badge clear, the met goal stays.
        (strip, _, badge) = apply(store, snapshot(state(goal(.complete), .idle)), connection: 2, row: nil)
        XCTAssertFalse(strip.unread)
        XCTAssertEqual(strip.goal?.objective, Self.objective)
        XCTAssertEqual(strip.goal?.status, .complete)
        XCTAssertNil(badge)

        // Shell only: the goal is cleared; nothing left to draw.
        (strip, _, _) = apply(store, snapshot(state(nil, .idle)), connection: 2, row: nil)
        XCTAssertNil(strip.goal)
        XCTAssertFalse(strip.isVisible)
    }

    /// A child that asks shows on the strip; the composer has no card for it.
    func testAChildRequestIsLabelledWithoutACard() {
        let child = FfiOpenRequest(kind: .approval, child: true, requestId: nil, entryId: nil, actionable: false)
        let strip = OpenThreadPresentation(state(nil, .working, request: child))
        XCTAssertEqual(strip.requestLabel, "A subagent waits on your approval")
        XCTAssertTrue(strip.isVisible)
    }

    /// A cached snapshot for another thread never replaces the open one, and opening a thread
    /// from it keeps its last snapshot as the covered feed.
    @MainActor
    func testCachedAndCoveredSnapshotsKeepTheirThread() {
        let store = CoreStore(scope: "covered-" + UUID().uuidString, deferOrbit: true)
        store.openThread(Self.thread)
        let open = snapshot(state(goal(.paused), .idle), synchronized: false)
        store.acceptThread(open, connectionId: 1)
        XCTAssertEqual(store.openThread, open)

        store.acceptThread(snapshot(state(nil, .working), thread: "t-other"), connectionId: 1)
        XCTAssertEqual(store.openThread, open, "another thread's snapshot is dropped")

        store.openThread("t-child")
        XCTAssertNil(store.openThread)
        XCTAssertEqual(store.coveredThread, open, "the covered thread keeps its feed and goal")
        XCTAssertEqual(store.coveredThread?.openState.goal?.status, .paused)
    }

    /// The inbox's Disconnected rule is the core's, the one the open thread's activity reads.
    func testTheInboxDisconnectedRuleIsTheCores() {
        XCTAssertFalse(connectionLost(status: .connected))
        XCTAssertFalse(connectionLost(status: .reconnecting(attempt: 1)))
        XCTAssertTrue(connectionLost(status: .reconnecting(attempt: 2)))
        XCTAssertTrue(connectionLost(status: .failed(message: "gone")))
    }
}
