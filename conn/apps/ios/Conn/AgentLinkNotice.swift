import Foundation

extension ThreadLink {
    /// What the shared resolver reads: a link without a task is `NotTaskAgent`, never sent to Hub.
    var target: FfiAgentLinkTarget {
        FfiAgentLinkTarget(taskId: taskId, agentId: agentId, attemptId: attemptId,
                           environmentId: environmentId, threadId: threadId)
    }
}

/// What the workspace tells the user about a task agent's link that does not open a
/// conversation. None of these connected, woke or contacted a Conn Server.
struct AgentLinkNotice: Equatable, Identifiable, Sendable {
    enum Kind: Equatable, Sendable {
        /// Hub kept only history: the task's record opens in the Tasks tab.
        case history(FfiAgentLinkHistoryState)
        /// Hub refused this device. What the link showed is cleared.
        case revoked
        /// Hub could not be asked. Try again resolves the same link again.
        case retryable
        /// Hub answered, but the link cannot open.
        case failed
    }

    let id: UInt64
    let kind: Kind
    let title: String
    let message: String
    /// The link Try again resolves (`retryable`), and whether it was pushed.
    let retry: PendingThreadLink?
    /// The link was opened above a screen (a thread): history opens above it too, so Back
    /// returns there.
    let push: Bool
    /// The task whose record a history notice opens.
    var taskId: Int64? = nil

    /// The notice for history Hub kept. Hub's metadata only: the task's record shows the rest.
    static func history(_ history: FfiAgentLinkHistory, id: UInt64, push: Bool) -> AgentLinkNotice {
        let task = history.taskId
        let why = switch history.reason {
        case .notStarted: "Task #\(task) never started, so its agent has no live conversation."
        case .asleep: "Task #\(task)’s Instance is asleep."
        case .gone: "Task #\(task) no longer has an Instance."
        case .notReady: "Task #\(task)’s Instance is not ready."
        case .staleEnvironment: "This conversation is no longer on task #\(task)’s Instance."
        case .noConversation: "This agent of task #\(task) has no conversation to open."
        }
        let kept = switch history.state {
        case .available: "Its history is kept: open #\(task) in Tasks to read it."
        case .incomplete:
            if let detail = history.detail?.trimmingCharacters(in: .whitespacesAndNewlines), !detail.isEmpty {
                "Its kept history is incomplete (\(detail)): open #\(task) in Tasks to read what was kept."
            } else {
                "Its kept history is incomplete: open #\(task) in Tasks to read what was kept."
            }
        case .unavailable: "No history was kept for it."
        case .archived: "Task #\(task)’s history was archived."
        }
        return AgentLinkNotice(id: id, kind: .history(history.state), title: "Agent history",
                               message: why + " " + kept, retry: nil, push: push, taskId: task)
    }

    /// The refusal for a link Hub revoked: Hub's own words when it sent any.
    static func revoked(_ revocation: FfiAgentLinkRevocation, id: UInt64) -> AgentLinkNotice {
        let hub = revocation.message.trimmingCharacters(in: .whitespacesAndNewlines)
        let fallback = switch revocation.reason {
        case .unauthenticated: "Sign in to Orbit again to open this agent."
        case .notANode: "This iPhone is not an active Orbit Node."
        case .accessRequired: "This iPhone no longer has access to task #\(revocation.taskId)’s Instance."
        case .forbidden: "Orbit refused to open this agent."
        }
        return AgentLinkNotice(id: id, kind: .revoked, title: "Can’t open this agent",
                               message: hub.isEmpty ? fallback : hub, retry: nil, push: false)
    }

    /// The notice for a link Hub did not resolve. A transport error is retryable and never reads
    /// as revoked; nothing falls back to a cached environment or a wake.
    static func error(_ error: Error, link: PendingThreadLink, id: UInt64) -> AgentLinkNotice {
        guard let error = error as? FfiAgentLinkError else {
            return AgentLinkNotice(id: id, kind: .retryable, title: "Couldn’t reach Orbit",
                                   message: "Orbit could not be asked about this agent. Try again.", retry: link, push: link.push)
        }
        switch error {
        case let .Transport(message):
            return AgentLinkNotice(id: id, kind: .retryable, title: "Couldn’t reach Orbit",
                                   message: Self.text(message, else: "Orbit could not be asked about this agent. Try again."),
                                   retry: link, push: link.push)
        case let .InvalidResponse(message), let .NotFound(message), let .Unavailable(message), let .InvalidTarget(message):
            return AgentLinkNotice(id: id, kind: .failed, title: "Can’t open this agent",
                                   message: Self.text(message, else: "Orbit could not open this agent."), retry: nil, push: link.push)
        }
    }

    private static func text(_ message: String, else fallback: String) -> String {
        let trimmed = message.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? fallback : trimmed
    }
}
