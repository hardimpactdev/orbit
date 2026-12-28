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

        // History without a matched saved copy never reads, never connects, and names its state.
        let expected: [(FfiAgentLinkHistoryState, TaskAgentPeek.Notice)] = [
            (.available, .notSaved), (.incomplete, .notSaved), (.archived, .archived), (.unavailable, .notSaved),
        ]
        for (state, notice) in expected {
            fixture.answer = .history(history: .init(taskId: 6296, reason: .asleep, agentId: 3171,
                                                     attemptId: 3, conversation: nil, state: state,
                                                     detail: "synthetic-private-value", transcript: nil))
            await rows.select(rows.agents[0])?.value
            XCTAssertEqual(peek.notice, notice)
            XCTAssertFalse(try XCTUnwrap(peek.notice).canRetry)
            XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains("synthetic-private-value"))
            XCTAssertNil(peek.destination)
            XCTAssertNil(peek.saved)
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
        state.phase = .agentLinkFailed(reason: .hubUnreachable)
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

/// The saved conversation of a finished agent, read through the production tap and rendering.
extension TaskRecordTabsTests {
    private static let secret = "synthetic-secret-7f3a"

    private static func message(_ id: String, _ kind: FfiAgentLinkMessageKind, _ text: String?) -> FfiAgentLinkMessage {
        .init(id: id, kind: kind, text: text, timestamp: nil)
    }

    private static let messages: [FfiAgentLinkMessage] = [
        message("u1", .user, "Review the change"),
        message("a1", .assistant, "Looks **good**, see [the diff](orbit://thread/current/other)."),
        message("a2", .assistant, nil),
        message("p1", .plan, "1. Ship it"),
    ]

    private static func saved(
        state: FfiAgentLinkHistoryState = .available, messages: [FfiAgentLinkMessage] = messages,
        omitted: UInt64? = 118, unreadable: UInt64 = 0, oversized: UInt64 = 0,
        issue: FfiAgentLinkCaptureIssue? = nil, taskId: Int64 = 6296, agentId: Int64? = 3171,
        attemptId: Int64? = 1549,
        // The conversation the tapped row shows (AgentFixture's implementer).
        conversation: FfiAgentLinkConversation? = .init(environmentId: "previous", threadId: "old-thread"),
        reason: FfiAgentLinkHistoryReason = .gone, transcript: Bool = true
    ) -> FfiAgentLinkDisposition {
        .history(history: .init(
            taskId: taskId, reason: reason, agentId: agentId, attemptId: attemptId, conversation: conversation,
            state: state, detail: secret,
            transcript: transcript ? .init(messages: messages, omittedActivity: omitted, unreadable: unreadable,
                                           oversized: oversized, issue: issue) : nil))
    }

    func testHistoryOpensSavedConversationReadOnlyAndBackReturnsToAgents() async throws {
        let fixture = AgentFixture(linked: true)
        let store = fixture.store
        let rows = fixture.rows
        let peek = store.agentPeek
        let originalInbox = store.inboxOwners.map(ObjectIdentifier.init)
        let originalLinks = store.linked.mapValues(ObjectIdentifier.init)
        let defaults = UserDefaults.standard
        let keys = ["workspace.route.fixture", "workspace.feedPositions", "workspace.selectedTab", "linkedSessions"]
        let before = keys.map { defaults.object(forKey: $0) as? NSObject }
        let existing = store.linked["current"]
        existing?.openThread("ordinary")
        fixture.answer = Self.saved()

        await rows.select(rows.agents[0])?.value

        // The same task-and-agent target as the live path, and nothing connects for it.
        XCTAssertEqual(fixture.targets, [.init(taskId: 6296, agentId: 3171, attemptId: nil,
                                                environmentId: nil, threadId: nil)])
        XCTAssertTrue(peek.isPresented.wrappedValue)
        XCTAssertNil(peek.destination)
        XCTAssertNil(peek.notice)
        XCTAssertTrue(fixture.sessions.isEmpty)
        XCTAssertTrue(fixture.existing.connects.isEmpty)
        XCTAssertTrue(fixture.primary.opened.isEmpty)
        XCTAssertNil(store.pendingLink)
        XCTAssertNil(store.agentLinkNotice)

        let saved = try XCTUnwrap(peek.saved)
        XCTAssertEqual(saved.title, "Implementer · Whole task")
        XCTAssertEqual(saved.attemptId, 1549)
        XCTAssertEqual(saved.rows.map(\.id), ["u1", "a1", "a2", "p1"])
        XCTAssertEqual(saved.rows.map(\.kind), [.user, .assistant, .assistant, .plan])
        XCTAssertNil(saved.rows[2].text)
        XCTAssertEqual(saved.activityLine, "Tool activity isn’t included · 118 activity items omitted")
        XCTAssertNil(saved.warning)
        XCTAssertFalse(String(describing: saved).contains(Self.secret))

        // The reader's rows render with the thread's own presentation, user and assistant apart.
        let header = try render(SavedConversationHeader(saved: saved))
        XCTAssertGreaterThan(header.size.height, 0)
        let images = try saved.rows.map { try render(SavedMessageRow(row: $0)) }
        XCTAssertTrue(images.allSatisfy { $0.size.height > 0 })
        XCTAssertNotEqual(images[0].pngData(), images[1].pngData())

        // Back returns to the Agents tab with nothing else changed.
        peek.isPresented.wrappedValue = false
        XCTAssertNil(peek.saved)
        XCTAssertNil(peek.agentId)
        XCTAssertNil(peek.notice)
        XCTAssertFalse(peek.isPresented.wrappedValue)
        XCTAssertEqual(store.inboxOwners.map(ObjectIdentifier.init), originalInbox)
        XCTAssertEqual(store.linked.mapValues(ObjectIdentifier.init), originalLinks)
        XCTAssertEqual(keys.map { defaults.object(forKey: $0) as? NSObject }, before)
        XCTAssertEqual(existing?.openThreadId, "ordinary")
        XCTAssertTrue(fixture.existing.closed.isEmpty)
        XCTAssertEqual(fixture.existing.signOuts, 0)

        // The live route is unchanged: a live answer still opens the held session.
        fixture.answer = nil
        await rows.select(rows.agents[0])?.value
        XCTAssertNil(peek.saved)
        XCTAssertNotNil(peek.destination)
        XCTAssertEqual(fixture.sessions.first?.connects, [fixture.live])
        peek.cancel()
    }

    func testSavedConversationNamesCountPartialAndMissingStates() async throws {
        XCTAssertEqual(SavedConversation.activityLine(nil), "Tool activity isn’t included")
        // Hub records the count even at zero; only a missing count goes unsaid.
        XCTAssertEqual(SavedConversation.activityLine(0), "Tool activity isn’t included · 0 activity items omitted")
        XCTAssertEqual(SavedConversation.activityLine(1), "Tool activity isn’t included · 1 activity item omitted")

        let fixture = AgentFixture()
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        let agent = rows.agents[0]

        // Partial with readable text: the text, marked partial in safe words.
        fixture.answer = Self.saved(state: .incomplete, omitted: nil, oversized: 1, issue: .timedOut)
        await rows.select(agent)?.value
        let partial = try XCTUnwrap(peek.saved)
        let warning = try XCTUnwrap(partial.warning)
        XCTAssertTrue(warning.contains("wasn’t saved"))
        XCTAssertTrue(warning.contains("ran out of time"))
        XCTAssertTrue(warning.contains("1 message was too long"))
        XCTAssertEqual(partial.activityLine, "Tool activity isn’t included")
        XCTAssertFalse(warning.contains(Self.secret))
        let withWarning = try render(SavedConversationHeader(saved: partial))
        fixture.answer = Self.saved()
        await rows.select(agent)?.value
        let whole = try render(SavedConversationHeader(saved: try XCTUnwrap(peek.saved)))
        XCTAssertGreaterThan(withWarning.size.height, whole.size.height)
        // Unreadable entries mark a whole copy partial too.
        fixture.answer = Self.saved(unreadable: 2)
        await rows.select(agent)?.value
        XCTAssertTrue(try XCTUnwrap(peek.saved?.warning).contains("2 saved entries can’t be shown"))

        // States without text each say what happened; none connects, none shows Hub's detail.
        let cases: [(FfiAgentLinkDisposition, TaskAgentPeek.Notice)] = [
            (Self.saved(messages: []), .empty),
            (Self.saved(state: .incomplete, messages: [], issue: .unavailable),
             .captureFailed(SavedConversation.issueText(.unavailable))),
            (Self.saved(state: .incomplete, messages: [], issue: nil),
             .captureFailed(SavedConversation.issueText(.other))),
            (Self.saved(state: .archived, transcript: false), .archived),
            (Self.saved(state: .unavailable, transcript: false), .notSaved),
            (Self.saved(state: .unavailable, reason: .noConversation, transcript: false), .missing),
            (Self.saved(transcript: false), .notSaved),
            (Self.saved(attemptId: nil), .notSaved),
            (Self.saved(conversation: nil), .notSaved),
            // Another round than the tapped row shows: refresh, never read it in its place.
            (Self.saved(conversation: .init(environmentId: "previous", threadId: "new-thread")), .moved),
            (Self.saved(conversation: .init(environmentId: "current", threadId: "old-thread")), .moved),
            (Self.saved(conversation: .init(environmentId: "current", threadId: "new-thread")), .moved),
            (Self.saved(state: .incomplete, messages: [],
                        conversation: .init(environmentId: "previous", threadId: "new-thread")), .moved),
            (Self.saved(state: .unavailable, conversation: .init(environmentId: "current", threadId: "old-thread"),
                        transcript: false), .moved),
            (Self.saved(taskId: 1), .unavailable),
            (Self.saved(agentId: 3172), .unavailable),
            (Self.saved(agentId: nil), .unavailable),
        ]
        for (answer, notice) in cases {
            fixture.answer = answer
            await rows.select(agent)?.value
            XCTAssertNil(peek.saved, "\(notice)")
            XCTAssertEqual(peek.notice, notice)
            XCTAssertFalse(try XCTUnwrap(peek.notice).canRetry)
            XCTAssertEqual(try XCTUnwrap(peek.notice).canRefresh, notice == .moved)
            XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains(Self.secret))
            XCTAssertEqual(peek.agentId, agent.id)
        }
        XCTAssertTrue(TaskAgentPeek.Notice.captureFailed(SavedConversation.issueText(.unavailable)).message
            .contains("couldn’t be read"))
        XCTAssertTrue(fixture.sessions.isEmpty)
        XCTAssertNil(fixture.store.agentLinkNotice)
    }

    func testMovedAgentAsksForARefreshAndLiveStaysFresh() async throws {
        let fixture = AgentFixture()
        let peek = fixture.store.agentPeek
        var refreshed = 0
        let rows = TaskAgentRows(agents: fixture.rows.agents, error: nil, taskId: 6296, store: fixture.store,
                                 refresh: { refreshed += 1 })
        let agent = rows.agents[0]
        // A valid export of the agent's newer round, for a tap on the round the list still shows.
        fixture.answer = Self.saved(conversation: .init(environmentId: "previous", threadId: "newer-thread"))
        await rows.select(agent)?.value
        XCTAssertNil(peek.saved)
        XCTAssertFalse(peek.isPresented.wrappedValue)
        XCTAssertEqual(peek.notice, .moved)
        XCTAssertTrue(try XCTUnwrap(peek.notice).canRefresh)
        XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains(Self.secret))
        XCTAssertGreaterThan(try render(rows).size.height, 0)
        rows.refresh?()
        XCTAssertEqual(refreshed, 1)
        XCTAssertTrue(fixture.sessions.isEmpty)
        // A changed environment is refused the same way.
        fixture.answer = Self.saved(conversation: .init(environmentId: "current", threadId: "old-thread"))
        await rows.select(agent)?.value
        XCTAssertEqual(peek.notice, .moved)
        // The tapped round's own copy opens.
        fixture.answer = Self.saved()
        await rows.select(agent)?.value
        XCTAssertEqual(peek.saved?.attemptId, 1549)
        // Live keeps following Hub's fresh choice, even to another thread than the list shows.
        fixture.answer = nil
        await rows.select(agent)?.value
        XCTAssertNil(peek.saved)
        XCTAssertEqual(peek.destination?.threadId, "new-thread")
        peek.cancel()
    }

    func testSavedLoadFailureRetriesFreshAndDenialNeverFallsBack() async throws {
        let fixture = AgentFixture()
        let rows = fixture.rows
        let peek = fixture.store.agentPeek
        let agent = rows.agents[0]
        fixture.error = .InvalidResponse(message: Self.secret)
        await rows.select(agent)?.value
        XCTAssertEqual(peek.notice, .loadFailed)
        XCTAssertTrue(try XCTUnwrap(peek.notice).canRetry)
        XCTAssertFalse(try XCTUnwrap(peek.notice).message.contains(Self.secret))
        fixture.error = .Transport(message: Self.secret)
        await rows.select(agent)?.value
        XCTAssertEqual(peek.notice, .transport)

        // Try again resolves afresh.
        fixture.error = nil
        fixture.answer = Self.saved()
        await rows.select(agent)?.value
        XCTAssertNotNil(peek.saved)
        XCTAssertEqual(fixture.targets.count, 3)

        // Denial clears the reader and never falls back to anything.
        fixture.answer = .revoked(revocation: .init(taskId: 6296, reason: .accessRequired, message: Self.secret))
        await rows.select(agent)?.value
        XCTAssertNil(peek.saved)
        XCTAssertEqual(peek.notice, .denied)
        XCTAssertFalse(try XCTUnwrap(peek.notice).canRetry)
        XCTAssertTrue(fixture.sessions.isEmpty)
        XCTAssertTrue(fixture.primary.opened.isEmpty)
    }

    func testLateSavedAnswerAfterBackReplacementOrAccountChangeIsIgnored() async throws {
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
            try XCTUnwrap(resume).resume(returning: Self.saved())
            await request?.value
            XCTAssertNil(store.agentPeek.saved, "\(exit)")
            XCTAssertFalse(store.agentPeek.isPresented.wrappedValue)
            XCTAssertEqual(store.agentPeek.notice, exit == .selection ? .missing : nil)
            XCTAssertTrue(fixture.sessions.isEmpty)
        }
    }

    func testSharedPresentationMatchesLiveAndSavedRowsWithoutActions() throws {
        let store = AgentFixture().store
        let text = "Looks **good**, see `main.rs`."
        // The same text draws the same in a live thread and a saved conversation.
        let live = try render(TimelineEntryRow(
            threadId: "t", entry: .assistant(id: "a1", markdown: text, streaming: false, createdAt: nil, runId: nil,
                                             status: .completed),
            store: store, detail: nil, interactive: true, onOpenThread: { _, _ in }, onTemplate: { _ in }))
        let saved = try render(SavedMessageRow(row: .init(id: "a1", kind: .assistant, text: text, timestamp: nil)))
        XCTAssertEqual(live.pngData(), saved.pngData())
        let liveUser = try render(ThreadMessage(text: "Review the change", date: nil, agent: false, files: [],
                                                detail: nil, store: store, threadId: "t", onOpenThread: { _, _ in }))
        let savedUser = try render(SavedMessageRow(row: .init(id: "u1", kind: .user, text: "Review the change",
                                                              timestamp: nil)))
        XCTAssertEqual(liveUser.pngData(), savedUser.pngData())

        // Live links route and templates call back; saved rows have neither.
        var opened: [ThreadLink] = []
        var templates: [String] = []
        let actions = MessageActions(openLink: { opened.append($0) }, template: { templates.append($0) })
        let thread = try XCTUnwrap(URL(string: "orbit://thread/current/other"))
        let web = try XCTUnwrap(URL(string: "https://example.invalid/diff"))
        XCTAssertEqual(actions.route(thread), .handled)
        XCTAssertEqual(actions.route(web), .system)
        XCTAssertEqual(opened.map(\.threadId), ["other"])
        actions.template?("Use $artifact-template-demo")
        XCTAssertEqual(templates, ["Use $artifact-template-demo"])
        let row = SavedMessageRow(row: .init(id: "a1", kind: .assistant, text: text, timestamp: nil))
        XCTAssertTrue(row.actions.isInert)
        XCTAssertEqual(row.actions.route(thread), .discarded)
        XCTAssertEqual(row.actions.route(web), .discarded)
        XCTAssertEqual(MessageActions.inert.route(thread), .discarded)
        XCTAssertEqual(opened.count, 1)
        XCTAssertEqual(templates.count, 1)

        // A template draws as its start-a-draft card only where it can act.
        let directive = #"::artifact-template{skill_name="artifact-template-demo" display_name="Demo" skill_directory="/tmp/demo" artifact_kind="document"}"#
        let liveTemplate = try render(AssistantMessageText(markdown: directive, timestamp: nil, actions: actions))
        let savedTemplate = try render(SavedMessageRow(row: .init(id: "a3", kind: .assistant, text: directive,
                                                                  timestamp: nil)))
        XCTAssertNotEqual(liveTemplate.pngData(), savedTemplate.pngData())
        XCTAssertEqual(savedTemplate.pngData(), try render(AssistantMessageText(markdown: directive, timestamp: nil)).pngData())

        // A live plan keeps its card and actions; a saved plan is inert assistant text.
        let livePlan = try render(TimelineEntryRow(
            threadId: "t", entry: .proposedPlan(id: "p1", runId: nil, title: "Plan", markdown: "1. Ship it",
                                                displayMarkdown: "1. Ship it", previewMarkdown: "1. Ship it",
                                                canCollapse: false, streaming: false, status: .completed, createdAt: nil),
            store: store, detail: nil, interactive: true, onOpenThread: { _, _ in }, onTemplate: { _ in }))
        let savedPlan = try render(SavedMessageRow(row: .init(id: "p1", kind: .plan, text: "1. Ship it", timestamp: nil)))
        XCTAssertNotEqual(livePlan.pngData(), savedPlan.pngData())
    }

    func testMessageLinksRouteByScheme() throws {
        var opened: [ThreadLink] = []
        var pages: [String] = []
        let live = MessageActions(openLink: { opened.append($0) }, openWebURL: { pages.append($0.absoluteString) })
        func route(_ text: String, _ actions: MessageActions) throws -> MessageActions.LinkOutcome {
            actions.route(try XCTUnwrap(URL(string: text), text))
        }
        let web = ["https://menbasic.test", "http://localhost:3000/app", "HTTPS://menbasic.test"]
        let threads = ["conn://thread/env/one", "orbit://thread/env/two"]
        let other = ["mailto:a@b.test", "javascript:alert(1)", "data:text/html,hi", "file:///etc/hosts", "https:nohost"]
        for url in web + threads { XCTAssertEqual(try route(url, live), .handled, url) }
        XCTAssertEqual(pages, web)
        XCTAssertEqual(opened.map(\.threadId), ["one", "two"])
        for url in other { XCTAssertEqual(try route(url, live), .system, url) }
        for url in web + threads + other { XCTAssertEqual(try route(url, .inert), .discarded, url) }
        XCTAssertEqual(pages.count, web.count, "nothing else reaches the browser")
        XCTAssertEqual(opened.count, threads.count)
        XCTAssertFalse(MessageActions(openWebURL: { _ in }).isInert)
    }

    private func assistantRow(_ markdown: String, streaming: Bool, status: FfiItemStatus) throws -> UIImage {
        try render(TimelineEntryRow(
            threadId: "t", entry: .assistant(id: "a1", markdown: markdown, streaming: streaming,
                                             createdAt: "2026-11-10T08:45:00Z", runId: nil, status: status),
            store: AgentFixture().store, detail: nil, interactive: true, onOpenThread: { _, _ in }, onTemplate: { _ in }))
    }

    /// The live row below the feed is the only working indicator: a streaming message is just its text.
    func testStreamingAssistantRowDrawsOnlyItsMarkdown() throws {
        let text = "Looks **good**, see `main.rs`."
        let streaming = try assistantRow(text, streaming: true, status: .running)
        let body = try render(MarkdownView(source: text, messageStyle: .assistant))
        XCTAssertEqual(streaming.size, body.size)
        XCTAssertEqual(streaming.pngData(), body.pngData())
        XCTAssertNotEqual(streaming.pngData(), try assistantRow("Another reply", streaming: true, status: .running).pngData())
    }

    func testFinishedAssistantRowsKeepCopyTimeAndInterruptedLabel() throws {
        let text = "Looks **good**, see `main.rs`."
        let sent = "2026-11-10T08:45:00Z"
        // The wrapper's long-press menu carries Copy and the sent time: the row must keep passing it
        // the text, the time and whether the stream has ended.
        for streaming in [true, false] {
            let message = AssistantMessageText(markdown: text, timestamp: sent, streaming: streaming)
            let reveal = Dictionary(uniqueKeysWithValues: Mirror(reflecting: message.body).children.compactMap { child in
                child.label.map { ($0, child.value) }
            })
            XCTAssertEqual(reveal["text"] as? String, text)
            XCTAssertEqual(reveal["timestamp"] as? String, sent)
            XCTAssertEqual(reveal["enabled"] as? Bool, !streaming)
        }

        let completed = try assistantRow(text, streaming: false, status: .completed)
        let interrupted = try assistantRow(text, streaming: false, status: .failed)
        XCTAssertGreaterThan(interrupted.size.height, completed.size.height)
        // The label waits for the stream to end.
        let stillStreaming = try assistantRow(text, streaming: true, status: .failed)
        XCTAssertEqual(stillStreaming.pngData(), completed.pngData())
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
