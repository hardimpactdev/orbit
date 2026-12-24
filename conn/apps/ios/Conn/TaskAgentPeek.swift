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

    enum Notice {
        case missing, history, denied, unavailable, transport, opening

        var message: String {
            switch self {
            case .missing: "This agent has no current conversation."
            case .history: "Live conversation unavailable. Saved messages can’t be viewed on iPhone."
            case .denied: "You don’t have access to this agent’s conversation."
            case .unavailable: "This agent’s live conversation is unavailable."
            case .transport: "Couldn’t reach Orbit to check this conversation."
            case .opening: "Couldn’t open the live conversation."
            }
        }

        var canRetry: Bool { self == .transport || self == .opening }
    }

    private(set) var agentId: Int64?
    private(set) var notice: Notice?
    private(set) var destination: Destination?
    @ObservationIgnored private var resolution: Task<Void, Never>?
    @ObservationIgnored private var timeout: Task<Void, Never>?
    @ObservationIgnored private var generation = 0
    @ObservationIgnored var makeSession: (SessionListener) throws -> ConnSession = { listener in
        try ConnSession(gatewayUrl: CoreStore.taskGateway, cacheDirectory: nil, listener: listener)
    }

    var isPresented: Binding<Bool> {
        Binding(
            get: { self.destination != nil },
            set: { shown in
                if !shown, self.destination != nil { self.cancel() }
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
                    fail(history.reason == .noConversation ? .missing : .history)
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
    }
}
