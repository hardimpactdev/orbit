import Observation
import SwiftUI

/// The task record owns the presentation. No WorkspaceRoute or linked store is created.
@MainActor
@Observable
final class TaskAgentPeek {
    struct Destination {
        let owner: CoreStore
        let threadId: String
    }

    enum Event { case ready, denied, failed }

    enum Notice: Equatable {
        case missing, denied, unavailable, transport, opening
        /// Hub answered off-contract or could not finish searching the task's history.
        case loadFailed
        /// History, with no saved copy of the agent's current conversation to read.
        case notSaved
        /// History, whose saved content `task:archive` removed.
        case archived
        /// History, saved whole with no messages.
        case empty
        /// History, whose capture failed before it kept any message: why, in safe words.
        case captureFailed(String)
        /// History for another conversation than the tapped row shows: the agent moved on since
        /// the list loaded. Refresh the list, never read the other round in its place.
        case moved

        var message: String {
            switch self {
            case .missing: "This agent has no current conversation."
            case .denied: "You don’t have access to this agent’s conversation."
            case .unavailable: "This agent’s live conversation is unavailable."
            case .transport: "Couldn’t reach Orbit to check this conversation."
            case .opening: "Couldn’t open the live conversation."
            case .loadFailed: "Couldn’t load this agent’s conversation from Orbit."
            case .notSaved: "The live conversation has ended and no saved copy is available."
            case .archived: "This task’s history was archived, so its saved messages were removed."
            case .empty: "The live conversation has ended. Its saved copy has no messages."
            case let .captureFailed(why): "The live conversation has ended and saving it failed. " + why
            case .moved: "This agent has moved to another conversation since this list loaded. Refresh to read it."
            }
        }

        var canRetry: Bool { self == .transport || self == .opening || self == .loadFailed }
        /// The task's agents must be read again before the row can open.
        var canRefresh: Bool { self == .moved }
    }

    private(set) var agentId: Int64?
    private(set) var notice: Notice?
    private(set) var destination: Destination?
    /// The saved conversation shown in place of a live one. Never stored.
    private(set) var saved: SavedConversation?
    @ObservationIgnored private var resolution: Task<Void, Never>?
    @ObservationIgnored private var timeout: Task<Void, Never>?
    @ObservationIgnored private var generation = 0
    @ObservationIgnored var makeSession: (SessionListener) throws -> ConnSession = { listener in
        try ConnSession(gatewayUrl: CoreStore.taskGateway, cacheDirectory: nil, listener: listener)
    }

    var isPresented: Binding<Bool> {
        Binding(
            get: { self.destination != nil || self.saved != nil },
            set: { shown in
                if !shown, self.destination != nil || self.saved != nil { self.cancel() }
            })
    }

    /// The roster may be stale. Require a current top-level conversation there, but let
    /// Hub choose the current thread now, without pinning a prior round or attempt.
    @discardableResult
    func select(_ agent: FfiTaskAgent, taskId: Int64, store: CoreStore) -> Task<Void, Never>? {
        store.supersedeLinks()
        agentId = agent.id
        guard taskId > 0, agent.id > 0, let current = agent.conversation,
            valid(current.environmentId), valid(current.threadId)
        else {
            notice = .missing
            return nil
        }
        let target = FfiAgentLinkTarget(
            taskId: taskId, agentId: agent.id, attemptId: nil,
            environmentId: nil, threadId: nil)
        let resolve = store.agentResolver()
        let request = generation
        timeout = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(30)) } catch { return }
            guard let self, !Task.isCancelled, generation == request else { return }
            fail(destination == nil ? .transport : .opening)
        }
        resolution = Task { [weak self] in
            guard !Task.isCancelled else { return }
            do {
                let result = try await resolve(target)
                guard let self, generation == request else { return }
                resolution = nil
                switch result {
                case .live(let link):
                    guard link.taskId == taskId, link.agentId == agent.id,
                        valid(link.environmentId), valid(link.threadId)
                    else {
                        fail(.unavailable)
                        return
                    }
                    open(link, request: request)
                case .history(let history):
                    show(history, agent: agent, taskId: taskId, tapped: current)
                case .revoked:
                    fail(.denied)
                case .notTaskAgent:
                    fail(.unavailable)
                }
            } catch {
                guard let self, generation == request else { return }
                switch error {
                case FfiAgentLinkError.NotFound, FfiAgentLinkError.InvalidTarget, FfiAgentLinkError.Unavailable:
                    fail(.unavailable)
                case FfiAgentLinkError.InvalidResponse:
                    fail(.loadFailed)
                default:
                    fail(.transport)
                }
            }
        }
        return resolution
    }

    private func valid(_ value: String) -> Bool {
        !value.isEmpty && value.rangeOfCharacter(from: .whitespacesAndNewlines.union(.controlCharacters)) == nil
    }

    /// Hub keeps only history: read the saved copy of this agent's current conversation, or say
    /// why there is none. The resolver matched task, agent, the fresh roster's current
    /// conversation and its top-level attempt; any other answer fails closed. Nothing connects.
    /// Saved content opens only for the conversation the tapped row shows: the same environment
    /// and thread. Live routing stays Hub's fresh choice.
    private func show(_ history: FfiAgentLinkHistory, agent: FfiTaskAgent, taskId: Int64,
                      tapped: FfiConversationRef) {
        guard history.taskId == taskId, history.agentId == agent.id else {
            fail(.unavailable)
            return
        }
        if history.state != .archived, let conversation = history.conversation,
           conversation.environmentId != tapped.environmentId || conversation.threadId != tapped.threadId {
            fail(.moved)
            return
        }
        let current = history.conversation.map { valid($0.environmentId) && valid($0.threadId) } ?? false
        switch history.state {
        case .archived:
            fail(.archived)
        case .unavailable:
            fail(history.reason == .noConversation ? .missing : .notSaved)
        case .available, .incomplete:
            guard current, history.attemptId != nil, let transcript = history.transcript else {
                fail(history.reason == .noConversation ? .missing : .notSaved)
                return
            }
            if let saved = SavedConversation(history: history, taskId: taskId, agentId: agent.id,
                                             title: agent.recordTitle) {
                timeout?.cancel()
                timeout = nil
                notice = nil
                self.saved = saved
            } else if history.state == .incomplete || transcript.unreadable > 0 {
                fail(.captureFailed(history.state == .incomplete
                    ? SavedConversation.issueText(transcript.issue) : "Its saved entries can’t be shown."))
            } else {
                fail(.empty)
            }
        }
    }

    private func open(_ link: FfiLiveAgentLink, request: Int) {
        do {
            let owner = try CoreStore(peeking: link, makeSession: makeSession) { [weak self] event in
                guard let self, generation == request else { return }
                switch event {
                case .ready:
                    timeout?.cancel()
                    timeout = nil
                case .denied:
                    fail(.denied)
                case .failed:
                    fail(.opening)
                }
            }
            destination = Destination(owner: owner, threadId: link.threadId)
        } catch {
            fail(.opening)
        }
    }

    private func fail(_ notice: Notice) {
        release()
        self.notice = notice
    }

    func cancel() {
        release()
        agentId = nil
        notice = nil
    }

    private func release() {
        generation &+= 1
        resolution?.cancel()
        resolution = nil
        timeout?.cancel()
        timeout = nil
        destination?.owner.disconnect()
        destination = nil
        saved = nil
    }
}
