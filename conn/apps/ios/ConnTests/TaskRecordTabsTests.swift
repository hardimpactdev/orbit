import SwiftUI
import UIKit
import XCTest
@testable import Conn

@MainActor
final class TaskRecordTabsTests: XCTestCase {
    func testTaskRecordTabs() {
        XCTAssertEqual(TaskRecordView.Section.allCases.map(\.label), ["Overview", "Objectives", "Agents"])
    }

    func testObjectiveRowsKeepBridgeOrderAndShowProgress() throws {
        let first = FfiTaskObjective(
            id: "fix", position: 1, title: "Remove the race", area: "Browser",
            verifyNote: "Check both fixtures.", requiresHostedCi: false, checked: true)
        let second = FfiTaskObjective(
            id: "browser-check", position: 2, title: "Run the browser checks", area: nil,
            verifyNote: nil, requiresHostedCi: true, checked: false)
        let rows = TaskObjectiveRows(objectives: [first, second])
        XCTAssertEqual(rows.objectives.map(\.position), [1, 2])
        XCTAssertEqual(rows.objectives.map(\.recordStatusText), ["Done · Browser", "Pending · Hosted CI"])
        let rendered = try render(rows)
        XCTAssertGreaterThan(rendered.size.height, 2 * 46)
        var withoutNote = first
        withoutNote.verifyNote = nil
        let shorter = try render(TaskObjectiveRows(objectives: [withoutNote, second]))
        XCTAssertGreaterThan(rendered.size.height, shorter.size.height)
    }

    func testAgentsRenderTaskAndSingleSubtaskScopesWithoutGrouping() throws {
        let rows = AgentFixture().rows
        XCTAssertEqual(rows.agents.map(\.recordTitle), ["Implementer · Whole task", "Reviewer · Subtask #42"])
        XCTAssertEqual(rows.agents.map(\.recordStatusText), ["Working · Demo", "Stopped · claude"])
        XCTAssertGreaterThanOrEqual(try render(rows).size.height, 2 * 46)
    }

    func testEmptyObjectivesAndRosterFailureRenderDistinctMessages() throws {
        let objectives = try render(TaskObjectiveRows(objectives: []))
        let store = AgentFixture().store
        let empty = try render(TaskAgentRows(agents: [], error: nil, taskId: 6296, store: store))
        let failure = try render(TaskAgentRows(agents: [], error: "Could not load agents.", taskId: 6296, store: store))
        XCTAssertGreaterThan(objectives.size.height, 0)
        XCTAssertGreaterThan(empty.size.height, 0)
        XCTAssertGreaterThan(failure.size.height, 0)
        XCTAssertNotEqual(empty.pngData(), failure.pngData())
        XCTAssertNotEqual(objectives.pngData(), empty.pngData())
    }

    private func render(_ rows: some View) throws -> UIImage {
        let content = VStack(alignment: .leading, spacing: 0) { rows }
            .font(.system(size: 14))
            .frame(width: 350, alignment: .leading)
        return try XCTUnwrap(ImageRenderer(content: content).uiImage)
    }
}

extension TaskRecordTabsTests {
    func testAgentRowFollowsFreshLiveTargetAndBackLeavesWorkspaceUntouched() async throws {
        for alreadyLinked in [false, true] {
            let fixture = AgentFixture(linked: alreadyLinked)
            let store = fixture.store
            let rows = fixture.rows
            let originalInbox = store.inboxOwners.map(ObjectIdentifier.init)
            let originalLinks = store.linked.mapValues(ObjectIdentifier.init)
            let defaults = UserDefaults.standard
            let route = defaults.data(forKey: "workspace.route.fixture")
            let positions = defaults.data(forKey: "workspace.feedPositions")
            let links = defaults.stringArray(forKey: "linkedSessions")
            let tab = defaults.string(forKey: "workspace.selectedTab")
            let steering = defaults.object(forKey: "steer.current.new-thread") as? Bool
            let existing = store.linked["current"]
            existing?.openThread("ordinary")
            let agent = rows.agents[0]
            await rows.select(agent)?.value

            XCTAssertEqual(fixture.targets, [.init(taskId: 6296, agentId: 3171, attemptId: nil,
                                                    environmentId: nil, threadId: nil)])
            let destination = try XCTUnwrap(store.agentPeek.destination)
            XCTAssertTrue(store.agentPeek.isPresented.wrappedValue)
            XCTAssertNil(store.pendingLink)
            XCTAssertTrue(destination.owner.isUnlistedInstance)
            XCTAssertFalse(destination.owner === existing)
            XCTAssertEqual(fixture.sessions.count, 1)
            let session = try XCTUnwrap(fixture.sessions.first)
            XCTAssertEqual(session.connects, [fixture.live])
            XCTAssertEqual(session.environment, "current")

            let workspace = WorkspaceRootView(store: store)
            let view = workspace.threadDestination(owner: destination.owner, threadId: destination.threadId, scope: nil)
            XCTAssertEqual(view.threadId, "new-thread")
            view.store.handleState(session.state())
            view.store.openThread(view.threadId)
            view.store.setFollowUpSteers(true, threadId: view.threadId)
            XCTAssertTrue(view.store.followUpSteers(view.threadId))
            XCTAssertEqual(session.opened, ["new-thread"])
            var snapshot = fixture.snapshot()
            view.store.handleThread(snapshot, connectionId: 1)
            XCTAssertEqual(view.store.openThread?.entries.count, 1)
            snapshot.entries.append(.user(id: "update", text: "Next message", createdAt: nil,
                                          createdByAgent: false, isSteer: false, runId: nil, attachments: []))
            view.store.handleThread(snapshot, connectionId: 1)
            XCTAssertEqual(view.store.openThread?.entries, snapshot.entries)
            view.store.recordPosition(FeedPosition(rowId: "e:update", itemId: "update", offset: 0),
                                      settled: true, threadId: view.threadId)
            XCTAssertEqual(store.inboxOwners.map(ObjectIdentifier.init), originalInbox)
            XCTAssertEqual(store.linked.mapValues(ObjectIdentifier.init), originalLinks)

            store.agentPeek.isPresented.wrappedValue = false
            XCTAssertNil(store.agentPeek.destination)
            XCTAssertNil(store.agentPeek.agentId)
            XCTAssertEqual(session.closed, ["new-thread"])
            XCTAssertEqual(session.signOuts, 1)
            XCTAssertEqual(fixture.existing.signOuts, 0)
            XCTAssertTrue(fixture.existing.closed.isEmpty)
            if alreadyLinked { XCTAssertEqual(existing?.openThreadId, "ordinary") }
            XCTAssertEqual(store.inboxOwners.map(ObjectIdentifier.init), originalInbox)
            XCTAssertEqual(store.linked.mapValues(ObjectIdentifier.init), originalLinks)
            XCTAssertEqual(defaults.stringArray(forKey: "linkedSessions"), links)
            XCTAssertEqual(defaults.data(forKey: "workspace.route.fixture"), route)
            XCTAssertEqual(defaults.data(forKey: "workspace.feedPositions"), positions)
            XCTAssertEqual(defaults.string(forKey: "workspace.selectedTab"), tab)
            XCTAssertEqual(defaults.object(forKey: "steer.current.new-thread") as? Bool, steering)

            let ordinary = workspace.threadDestination(owner: store, threadId: "inbox", scope: "")
            ordinary.store.openThread(ordinary.threadId)
            XCTAssertEqual(fixture.primary.opened, ["inbox"])
            XCTAssertEqual(fixture.targets.count, 1)
        }
    }

    func testNoCurrentConversationAndNonLiveAnswersNeverConnectEvenWhenLinked() async throws {
        let fixture = AgentFixture(linked: true)
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        // The reviewer in task_agents_6296.json has an older round but no top-level conn.
        XCTAssertNil(rows.select(rows.agents[1]))
        XCTAssertEqual(peek.notice, .missing)
        var malformed = rows.agents[0]
        malformed.conversation?.threadId = "  "
        XCTAssertNil(rows.select(malformed))
        XCTAssertTrue(fixture.targets.isEmpty)

        for state: FfiAgentLinkHistoryState in [.available, .incomplete, .archived, .unavailable] {
            fixture.answer = .history(history: .init(taskId: 6296, reason: .asleep, agentId: 3171,
                                                     attemptId: 3, conversation: nil, state: state,
                                                     detail: "synthetic-private-value"))
            await rows.select(rows.agents[0])?.value
            XCTAssertEqual(peek.notice, .history)
            XCTAssertTrue(try XCTUnwrap(peek.notice).message.contains("unavailable"))
            XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains("synthetic-private-value"))
            XCTAssertNil(peek.destination)
            XCTAssertNil(fixture.store.agentLinkNotice)
        }
        fixture.answer = .revoked(revocation: .init(taskId: 6296, reason: .forbidden,
                                                    message: "synthetic-private-value"))
        await rows.select(rows.agents[0])?.value
        XCTAssertEqual(peek.notice, .denied)
        XCTAssertFalse(try XCTUnwrap(peek.notice).canRetry)
        XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains("synthetic-private-value"))
        fixture.answer = .notTaskAgent
        await rows.select(rows.agents[0])?.value
        XCTAssertEqual(peek.notice, .unavailable)
        fixture.answer = .live(link: .init(taskId: 6296, agentId: 3172, role: nil,
                                            environmentId: "current", threadId: "wrong"))
        await rows.select(rows.agents[0])?.value
        XCTAssertEqual(peek.notice, .unavailable)
        XCTAssertNil(peek.destination)
        XCTAssertTrue(fixture.sessions.isEmpty)
        XCTAssertTrue(fixture.existing.connects.isEmpty)
        XCTAssertTrue(fixture.existing.opened.isEmpty)
        XCTAssertTrue(fixture.primary.opened.isEmpty)
    }

    func testLiveAgentWithoutServingNodeGrantReturnsToAgentsWithoutRetry() async throws {
        let fixture = AgentFixture(linked: true)
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        await rows.select(rows.agents[0])?.value
        let destination = try XCTUnwrap(peek.destination)
        let session = try XCTUnwrap(fixture.sessions.first)
        XCTAssertEqual(session.connects, [fixture.live])
        var state = session.state()
        state.phase = .agentLinkFailed(reason: .accessDenied)
        destination.owner.handleState(state)

        XCTAssertFalse(peek.isPresented.wrappedValue)
        XCTAssertEqual(peek.agentId, rows.agents[0].id)
        let notice = try XCTUnwrap(peek.notice)
        XCTAssertEqual(notice, .denied)
        XCTAssertFalse(notice.canRetry)
        XCTAssertTrue(destination.owner.sessionHistory.isEmpty)
        XCTAssertNil(destination.owner.lastError)
        XCTAssertEqual(session.signOuts, 1)
        XCTAssertTrue(fixture.existing.opened.isEmpty)
        XCTAssertEqual(fixture.existing.signOuts, 0)
    }

    func testRetryResolvesAgainAndSessionAndThreadFailuresUseSafeNotices() async throws {
        let fixture = AgentFixture()
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        let agent = rows.agents[0]
        let sensitive = "synthetic-private-value"
        fixture.error = .Transport(message: sensitive)
        await rows.select(agent)?.value
        XCTAssertTrue(fixture.sessions.isEmpty)
        XCTAssertEqual(peek.notice, .transport)
        XCTAssertTrue(try XCTUnwrap(peek.notice).canRetry)
        XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains(sensitive))

        fixture.error = nil
        await rows.select(agent)?.value
        let held = try XCTUnwrap(peek.destination)
        var state = try XCTUnwrap(fixture.sessions.last).state()
        state.phase = .agentLinkFailed(reason: .gatewayUnreachable)
        held.owner.handleState(state)
        XCTAssertNil(peek.destination)
        XCTAssertEqual(peek.notice, .opening)
        XCTAssertTrue(try XCTUnwrap(peek.notice).canRetry)

        await rows.select(agent)?.value
        let failed = try XCTUnwrap(peek.destination)
        let failedSession = try XCTUnwrap(fixture.sessions.last)
        state.phase = .failed(message: sensitive, detail: sensitive, retry: .environment(environmentId: "current", fromLink: true))
        failed.owner.handleState(state)
        XCTAssertTrue(failed.owner.sessionHistory.isEmpty)
        XCTAssertNil(failed.owner.lastError)
        XCTAssertNil(peek.destination)
        XCTAssertEqual(peek.notice, .opening)
        XCTAssertTrue(try XCTUnwrap(peek.notice).canRetry)
        XCTAssertEqual(failedSession.signOuts, 1)

        await rows.select(agent)?.value
        let retried = try XCTUnwrap(peek.destination)
        retried.owner.openThread(retried.threadId)
        failedSession.listener?.onError(message: sensitive)
        await Task.yield()
        XCTAssertTrue(peek.destination?.owner === retried.owner)
        let listener = try XCTUnwrap(fixture.sessions.last?.listener)
        listener.onError(message: sensitive)
        for _ in 0..<100 where peek.destination != nil { await Task.yield() }
        XCTAssertNil(retried.owner.lastError)
        XCTAssertNil(peek.destination)
        XCTAssertEqual(peek.notice, .opening)
        XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains(sensitive))
        fixture.answer = .revoked(revocation: .init(taskId: 6296, reason: .accessRequired, message: sensitive))
        await rows.select(agent)?.value
        XCTAssertEqual(peek.notice, .denied)
        XCTAssertEqual(fixture.targets.count, 5)
        XCTAssertEqual(fixture.sessions.count, 3)
        XCTAssertEqual(fixture.sessions.map(\.signOuts), [1, 1, 1])
    }

    func testMissingThreadReturnsToAgentsAndReleasesOnlyThePeek() async throws {
        let fixture = AgentFixture(linked: true)
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        await rows.select(rows.agents[0])?.value
        let destination = try XCTUnwrap(peek.destination)
        destination.owner.openThread(destination.threadId)
        let session = try XCTUnwrap(fixture.sessions.first)
        let listener = try XCTUnwrap(session.listener)
        listener.onThreadDeleted(connectionId: 1, threadId: destination.threadId)
        for _ in 0..<100 where peek.destination != nil { await Task.yield() }
        XCTAssertFalse(peek.isPresented.wrappedValue)
        XCTAssertEqual(peek.notice, .opening)
        XCTAssertEqual(session.signOuts, 1)
        XCTAssertEqual(fixture.existing.signOuts, 0)
    }

    func testLateLiveAfterBackReplacementOrAccountChangeIsIgnored() async throws {
        enum Exit: CaseIterable { case back, selection, account, signOut }
        for exit in Exit.allCases {
            let fixture = AgentFixture()
            let rows = fixture.rows
            let store = fixture.store
            var resume: CheckedContinuation<FfiAgentLinkDisposition, Never>?
            let pending = expectation(description: "resolving")
            store.resolveAgentLink = { _ in
                await withCheckedContinuation { continuation in
                    resume = continuation
                    pending.fulfill()
                }
            }
            let request = rows.select(rows.agents[0])
            await fulfillment(of: [pending], timeout: 2)
            switch exit {
            case .back: store.agentPeek.cancel()
            case .signOut: store.disconnect()
            case .selection: rows.select(rows.agents[1])
            case .account:
                var state = fixture.primary.state()
                state.revision += 1
                state.identityEpoch += 1
                store.handleState(state)
            }
            try XCTUnwrap(resume).resume(returning: fixture.live)
            await request?.value
            XCTAssertTrue(fixture.sessions.isEmpty)
            XCTAssertNil(store.agentPeek.destination)
            XCTAssertEqual(store.agentPeek.notice, exit == .selection ? .missing : nil)
        }
    }
}

/// Mirrors the bridge's two rows for task_agents_6296.json. The live answer has moved since the roster read.
@MainActor
private final class AgentFixture {
    let primary = AgentSession(noHandle: .init())
    let existing = AgentSession(noHandle: .init())
    let store: CoreStore
    let rows: TaskAgentRows
    var sessions: [AgentSession] = []
    var targets: [FfiAgentLinkTarget] = []
    var answer: FfiAgentLinkDisposition?
    var error: FfiAgentLinkError?
    let live = FfiAgentLinkDisposition.live(link: .init(taskId: 6296, agentId: 3171, role: .implementer,
                                                       environmentId: "current", threadId: "new-thread"))

    init(linked: Bool = false) {
        let implementer = FfiTaskAgent(
            id: 3171, role: .implementer, scope: "per_task_group", subtaskId: nil, provider: "codex",
            driverKind: "codex", model: "Demo", effort: nil, state: .working, stateText: "Working",
            stateTone: .info, createdAt: nil, conversation: .init(environmentId: "previous", threadId: "old-thread"))
        let reviewer = FfiTaskAgent(
            id: 3172, role: .reviewer, scope: "per_subtask", subtaskId: 42, provider: "claude",
            driverKind: "claudeAgent", model: nil, effort: nil, state: .stopped, stateText: "Stopped",
            stateTone: .muted, createdAt: nil, conversation: nil)
        store = CoreStore(scope: "fixture", session: primary)
        rows = TaskAgentRows(agents: [implementer, reviewer], error: nil, taskId: 6296, store: store)
        if linked {
            existing.environment = "current"
            store.registerLinked(CoreStore(scope: "current", session: existing))
        }
        store.resolveAgentLink = { [unowned self] target in
            targets.append(target)
            if let error { throw error }
            return answer ?? live
        }
        store.agentPeek.makeSession = { [unowned self] listener in
            let session = AgentSession(noHandle: .init())
            session.listener = listener
            sessions.append(session)
            return session
        }
    }

    func snapshot() -> FfiThreadSnapshot {
        .init(hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false,
              historyRequestId: nil, historyFailed: false, threadId: "new-thread", projectId: "demo",
              title: "Live", branch: nil, modelLabel: nil, modelInstanceId: nil, activeExecutedModel: nil,
              entries: [.user(id: "first", text: "First", createdAt: nil, createdByAgent: false,
                              isSteer: false, runId: nil, attachments: [])],
              outbox: [], feedDetails: [:], delegatedTaskIds: [:], workGroups: [], working: true,
              activeRunId: "running", queuedCount: 0, synchronized: true, pendingApprovals: [],
              pendingQuestion: nil, activeWorkStartedAtMs: nil, serverClockOffsetMs: 0, turnAgents: nil,
              queueRows: [], openState: .init(goal: nil, activity: .working, pendingRequest: nil,
                                              unread: false, staleRequestEntryIds: []))
    }
}

/// No network, discovery or saved session. Only the resolved-link connection is implemented.
private final class AgentSession: ConnSession, @unchecked Sendable {
    var listener: SessionListener?
    var environment = "fixture"
    var connects: [FfiAgentLinkDisposition] = []
    var opened: [String] = []
    var closed: [String] = []
    var signOuts = 0

    override func state() -> FfiSessionState {
        .init(revision: 1, connectionId: 1, phase: .live(status: .connected), serverUrl: nil,
              environmentId: environment, offlineReady: false, showsOffline: false, hasConnected: true,
              identityEpoch: 0, failedTries: 0, startRetries: 0, inGrace: false)
    }
    override func connectAgentLink(environmentId: String, disposition: FfiAgentLinkDisposition) -> Bool {
        environment = environmentId
        connects.append(disposition)
        return true
    }
    override func core() -> ConnCore? { nil }
    override func publishedShell(connectionId: UInt64) -> FfiShellSnapshot? { nil }
    override func openThread(threadId: String) { opened.append(threadId) }
    override func closeThread(threadId: String) { closed.append(threadId) }
    override func signOut() { signOuts += 1 }
}
