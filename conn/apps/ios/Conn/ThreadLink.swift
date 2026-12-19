import Foundation

/// A thread to open, from an `orbit://thread/<environment>/<thread>` URL, a message's link or a
/// Tasks panel `openTaskAgent` handoff. A task agent's link also names its task and, when known,
/// the agent and attempt; Hub resolves those (`OrbitCore.resolveAgentLink`) before anything
/// connects. A link without a task is a bare thread link: an ordinary thread, never looked up.
struct ThreadLink: Equatable, Sendable {
    let environmentId: String
    let threadId: String
    /// The task, for a task agent's link.
    let taskId: Int64?
    /// Orbit's agent record ID, never a Conn thread ID.
    let agentId: Int64?
    /// Hub's attempt ID, when the link names one attempt.
    let attemptId: Int64?

    init(environmentId: String, threadId: String, taskId: Int64? = nil, agentId: Int64? = nil, attemptId: Int64? = nil) {
        self.environmentId = environmentId
        self.threadId = threadId
        self.taskId = taskId
        self.agentId = agentId
        self.attemptId = attemptId
    }

    /// Query keys naming the task, agent and attempt of a task agent's link (`?taskId=42`, or
    /// `?task_id=42`).
    private static let taskKeys = ["taskId", "task_id"]
    private static let agentKeys = ["agentId", "agent_id"]
    private static let attemptKeys = ["attemptId", "attempt_id"]

    /// `orbit://thread/<environment>/<thread>`, the older `conn://thread/<environment>/<thread>`,
    /// or the agents' `t3-thread://v2/<environment>/<thread>`. The older forms stay readable for
    /// links already written in messages and notes. Any of them may name a task agent's
    /// `taskId`, `agentId` and `attemptId` in the query; a link whose identity is not a positive
    /// integer is refused, never opened as a bare thread link.
    init?(url: URL) {
        guard ((url.scheme == "orbit" || url.scheme == "conn") && url.host() == "thread")
            || (url.scheme == "t3-thread" && url.host() == "v2") else { return nil }
        let parts = url.pathComponents.filter { $0 != "/" }
        guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else { return nil }
        let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
        func id(_ keys: [String]) -> Int64?? {
            let values = items.filter { keys.contains($0.name) }
            guard !values.isEmpty else { return .some(nil) }
            guard values.count == 1, let text = values[0].value, let value = Int64(text), value > 0 else { return nil }
            return .some(value)
        }
        guard let taskId = id(Self.taskKeys), let agentId = id(Self.agentKeys), let attemptId = id(Self.attemptKeys) else {
            return nil
        }
        environmentId = parts[0]
        threadId = parts[1]
        self.taskId = taskId
        self.agentId = agentId
        self.attemptId = attemptId
    }
}

/// A resolved link the workspace opens.
struct PendingThreadLink: Equatable, Sendable {
    let link: ThreadLink
    /// Push it above the current screen (opened from a thread or a panel), so Back returns there.
    let push: Bool
}
